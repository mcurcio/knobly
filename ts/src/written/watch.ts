/**
 * The watch (spec 6.11): a loop, run on the program's own `for await`, that hands over a new load each time the files
 * change. It looks again through the document source (the questions the last load asked, `answers.ts`), loads again
 * only when an answer differs (at once after `check ()` or a "finished" notice, else once two looks in a row agree,
 * so a save caught half done is not handed over), and sends an event only when the state differs from the last event
 * sent. Nothing queues: each event holds the files as they are when it is asked for. The watcher runs the same loop
 * for the program and calls its listener. Package-internal: programs see `Watch` and `Watcher` (gen/api/written.ts).
 */

import { lookAgain, sameAnswers, type Answer } from "./answers.js";
import type { DocumentGraph } from "./graph.js";
import { MisuseError, type ReadError } from "../gen/api/errors.js";
import type { ChangeNotices, DocumentSource, NoticeHandle, NoticeTargets } from "../gen/api/io.js";
import { NoticeKind, WatchEventKind } from "../gen/api/kinds.js";
import type * as api from "../gen/api/written.js";

/** What one load gave the watch: the graph, or the read error that ended it; with the answers it got either way. */
export type LoadResult =
  | { readonly answers: readonly Answer[]; readonly graph: DocumentGraph; readonly error?: undefined }
  | { readonly answers: readonly Answer[]; readonly error: ReadError; readonly graph?: undefined };

/**
 * Why the watch looks: `check ()` and a "finished" notice load a changed answer at once (urgent); a "changed" notice
 * and the clock wait for two looks to agree. Ordered weakest first, so the strongest reason that came while the watch
 * was busy is the one kept.
 */
const Reason = { Timer: 0, Changed: 1, Urgent: 2 } as const;
type Reason = (typeof Reason)[keyof typeof Reason];

const DEFAULT_CHECK_SECONDS = 0.5;

/** The longest delay one timer takes (2^31-1 ms, about 24.8 days); a longer one fires at once, so it is re-armed. */
const LONGEST_TIMER_MS = 2 ** 31 - 1;

/** The watch's own options, checked when it is made. @throws MisuseError unless check seconds is finite and above 0 */
export function checkSecondsOf(value: unknown): number {
  if (value === undefined) return DEFAULT_CHECK_SECONDS;
  if (typeof value !== "number" || !Number.isFinite(value) || value <= 0) {
    throw new MisuseError(`watch: checkSeconds must be a finite number of seconds above 0, not ${typeof value === "number" ? String(value) : typeof value}`);
  }
  return value;
}

export class Watch implements api.Watch {
  private closed = false;
  private reason: Reason | undefined;
  private wake: (() => void) | undefined;
  private readonly iterator: AsyncGenerator<api.WatchEvent, void, undefined>;
  private notices: { readonly handle: NoticeHandle | undefined; active: boolean } | undefined;
  private readonly onAbort = (): void => this.wake?.();

  /**
   * `load` loads the root once with the watch's overrides (they were checked when the watch was made); `source` is
   * the one the loads read through, which the look asks again.
   */
  constructor(
    private readonly load: () => Promise<LoadResult>,
    private readonly source: DocumentSource,
    private readonly checkSeconds: number,
    private readonly changeNotices: ChangeNotices | undefined,
    private readonly signal: AbortSignal | undefined,
  ) {
    this.iterator = this.events();
    signal?.addEventListener("abort", this.onAbort, { once: true });
  }

  [Symbol.asyncIterator](): AsyncIterator<api.WatchEvent> {
    return this.iterator;
  }

  check(): void {
    this.poke(Reason.Urgent);
  }

  close(): void {
    if (this.closed) return;
    this.closed = true;
    this.signal?.removeEventListener("abort", this.onAbort);
    this.stopNotices();
    this.wake?.();
  }

  private poke(reason: Reason): void {
    if (this.closed) return;
    if (this.reason === undefined || reason > this.reason) this.reason = reason;
    this.wake?.();
  }

  /** Whether the loop must end now: closed, or aborted (which closes it and rejects the step with the abort error). */
  private ended(): boolean {
    if (this.signal?.aborted === true) {
      this.close();
      throw this.signal.reason;
    }
    return this.closed;
  }

  private async *events(): AsyncGenerator<api.WatchEvent, void, undefined> {
    try {
      if (this.ended()) return;
      let sent: api.WatchEvent;
      let last: readonly Answer[];
      {
        const first = await this.load();
        if (this.ended()) return;
        last = first.answers;
        this.startNotices(first.answers);
        sent = eventOf(first);
        yield sent;
      }
      let previousLook: Answer[] | undefined;
      // Each step: look at once, then on each reason to look (a check, a notice, the clock) until an event goes out.
      let reason = this.takeReason();
      for (;;) {
        if (this.ended()) return;
        const look = await lookAgain(this.source, last);
        if (this.ended()) return;
        if (sameAnswers(look, last)) {
          previousLook = undefined;
        } else if (reason === Reason.Urgent || (previousLook !== undefined && sameAnswers(look, previousLook))) {
          previousLook = undefined;
          const result = await this.load();
          if (this.ended()) return;
          last = result.answers;
          this.startNotices(result.answers);
          const event = changed(sent, result);
          if (event !== undefined) {
            sent = event;
            yield event;
            reason = this.takeReason();
            continue; // the next step looks at once
          }
        } else {
          previousLook = look;
        }
        reason = await this.nextReason();
      }
    } finally {
      this.close();
    }
  }

  /** The reason that came while the watch was busy (a check, a notice), or the clock's. */
  private takeReason(): Reason {
    const reason = this.reason ?? Reason.Timer;
    this.reason = undefined;
    return reason;
  }

  /** Wait for a check, a notice, close, an abort, or check seconds since the last look; return why. */
  private async nextReason(): Promise<Reason> {
    if (this.reason === undefined && !this.closed && this.signal?.aborted !== true) {
      await new Promise<void>((resolve) => {
        let remaining = this.checkSeconds * 1000;
        let timer: ReturnType<typeof setTimeout>;
        const arm = (): void => {
          const delay = Math.min(remaining, LONGEST_TIMER_MS);
          remaining -= delay;
          timer = setTimeout(remaining > 0 ? arm : resolve, delay);
        };
        arm();
        this.wake = () => {
          clearTimeout(timer);
          resolve();
        };
      });
      this.wake = undefined;
    }
    return this.takeReason();
  }

  /** Start the notices for what the last load asked, then close the old ones; a failure only leaves the clock. */
  private startNotices(answers: readonly Answer[]): void {
    if (this.changeNotices === undefined || this.closed) return;
    const notices: { handle: NoticeHandle | undefined; active: boolean } = { handle: undefined, active: true };
    const notify = (kind: NoticeKind): void => {
      if (notices.active) this.poke(kind === NoticeKind.Finished ? Reason.Urgent : Reason.Changed);
    };
    try {
      notices.handle = this.changeNotices.start(targetsOf(answers), notify);
    } catch {
      // Notices only make a look come sooner: the clock is the guarantee (spec 6.11).
    }
    this.stopNotices();
    this.notices = notices;
  }

  private stopNotices(): void {
    const old = this.notices;
    this.notices = undefined;
    if (old === undefined) return;
    old.active = false;
    try {
      old.handle?.close();
    } catch {
      // The old notices are no longer listened to; nothing is left to report.
    }
  }
}

/** The event a load's result is: loaded, or unreadable when the load failed with a read error. */
function eventOf(result: LoadResult): api.WatchEvent {
  return result.graph !== undefined
    ? { kind: WatchEventKind.Loaded, graph: result.graph }
    : { kind: WatchEventKind.Unreadable, error: result.error };
}

/**
 * The event to send after a load, or undefined when the state is the last event's: loaded after loaded only when the
 * answers differ (compared exactly); unreadable never twice in a row; loaded after unreadable always.
 */
function changed(sent: api.WatchEvent, result: LoadResult): api.WatchEvent | undefined {
  if (sent.kind === WatchEventKind.Loaded && result.graph !== undefined) {
    return sameAnswers((sent.graph as DocumentGraph).answers, result.answers) ? undefined : eventOf(result);
  }
  if (sent.kind === WatchEventKind.Unreadable && result.graph === undefined) return undefined;
  return eventOf(result);
}

/** What a change notices adapter watches: every path the load read and every spec it resolved. */
function targetsOf(answers: readonly Answer[]): NoticeTargets {
  return {
    reads: answers.flatMap((a) => (a.tag === "read" ? [a.path] : [])),
    specs: answers.flatMap((a) => (a.tag === "resolve" ? [{ spec: a.spec, parentPath: a.parentPath }] : [])),
  };
}

export class Watcher implements api.Watcher {
  readonly done: Promise<void>;

  constructor(
    private readonly watch: Watch,
    listener: api.WatchListener,
  ) {
    this.done = (async () => {
      try {
        for await (const event of watch) await listener(event);
      } finally {
        watch.close();
      }
    })();
    // A rejection only a program that awaits done should see: without this, one nobody awaits is unhandled.
    this.done.catch(() => undefined);
  }

  check(): void {
    this.watch.check();
  }

  close(): void {
    this.watch.close();
  }
}
