"""The watch (spec 6.11): a loop, stepped by the program's own ``for event in watch`` (a blocking generator over the
watch, whose ``check()`` and ``close()`` work from any thread while another blocks in a step), that hands over a new
load each time the files change. It looks again through the document source (the questions the last load asked,
``_answers``), loads again only when an answer differs (at once after ``check()`` or a "finished" notice, else once two
looks in a row agree, so a save caught half done is not handed over), and sends an event only when the state differs
from the last event sent. Nothing queues: each event holds the files as they are when it is asked for. ``Watcher``
runs the same loop on one knobly thread and calls the program's listener. Private; a port of ts/src/written/watch.ts.
"""

from __future__ import annotations

import contextlib
import enum
import math
import threading
import time
from collections.abc import Callable, Iterator
from types import TracebackType
from typing import final

from knobly._api import written as api
from knobly._api.io import ChangeNotices, DocumentSource, NoticeHandle, NoticeTargets, WatchedSpec
from knobly._api.kinds import NoticeKind
from knobly._api.written import LoadedEvent, UnreadableEvent, WatchEvent, WatchListener
from knobly.written._answers import Answer, ReadAnswer, ResolveAnswer, look_again
from knobly.written._read import LoadResult

DEFAULT_CHECK_SECONDS = 0.5


class _Reason(enum.IntEnum):
    """Why the watch looks: ``check()`` and a "finished" notice load a changed answer at once (urgent); a "changed"
    notice and the clock wait for two looks to agree. Ordered weakest first, so the strongest reason that came while
    the watch was busy is the one kept."""

    TIMER = 0
    CHANGED = 1
    URGENT = 2


def check_seconds_of(value: object) -> float:
    """The watch's check seconds, checked when it is made: None gives the default (0.5). Raises ValueError (misuse)
    unless it is a finite number (int or float, not bool) above 0."""
    if value is None:
        return DEFAULT_CHECK_SECONDS
    if isinstance(value, bool) or not isinstance(value, int | float) or not math.isfinite(value) or value <= 0:
        raise ValueError(f"watch: check_seconds must be a finite number of seconds above 0, not {value!r}")
    return float(value)


def _wait(condition: threading.Condition, seconds: float) -> None:
    """Wait on ``condition`` (held) for a notify or ``seconds``: the watch's clock. One seam, for the tests' clock.
    A wait longer than the platform's lock can take (``threading.TIMEOUT_MAX``, about 292 years on Linux; any finite
    check seconds is allowed) is waited in pieces."""
    deadline = time.monotonic() + seconds
    while (remaining := deadline - time.monotonic()) > 0:
        if condition.wait(min(remaining, threading.TIMEOUT_MAX)):
            return


class _Notices:
    """One start of the change notices: its handle, and whether its notify is still listened to."""

    __slots__ = ("active", "handle")

    def __init__(self) -> None:
        self.active = True
        self.handle: NoticeHandle | None = None


# Made by Processor.watch only. Its docs are the schema's (knobly._docs).
@final
class Watch(api.Watch):
    __slots__ = (
        "_change_notices",
        "_check_seconds",
        "_closed",
        "_condition",
        "_last",
        "_load",
        "_notices",
        "_reason",
        "_sent",
        "_source",
        "_step",
    )

    def __init__(
        self,
        load: Callable[[], LoadResult],
        source: DocumentSource,
        check_seconds: float,
        notices: ChangeNotices | None,
    ) -> None:
        """``load`` loads the root once with the watch's overrides (checked when the watch was made); ``source`` is
        the one the loads read through, which the look asks again."""
        self._load = load
        self._source = source
        self._check_seconds = check_seconds
        self._change_notices = notices
        # Guards _closed, _reason and _notices; waited on between looks. Never held across a call into the source or
        # the notices, so a notify (from the notices' own thread) never waits behind a look.
        self._condition = threading.Condition()
        self._closed = False
        self._reason: _Reason | None = None
        self._notices: _Notices | None = None
        # One step at a time, whichever thread takes it; the step's own state below is the stepping thread's.
        self._step = threading.Lock()
        self._sent: WatchEvent | None = None
        self._last: tuple[Answer, ...] = ()

    def __iter__(self) -> Iterator[WatchEvent]:
        return self._events()

    def _events(self) -> Iterator[WatchEvent]:
        # The iteration is a generator over the watch, never the watch itself: check() and close() are the watch's,
        # safe from any thread while this one blocks in a step. Its finally closes the watch when the loop ends early
        # (break, an exception, or the generator dropped), as spec 6.11 asks.
        try:
            while True:
                with self._step:
                    event = self._next()
                if event is None:
                    return
                yield event
        finally:
            self.close()

    def __enter__(self) -> Watch:
        return self

    def __exit__(
        self, kind: type[BaseException] | None, error: BaseException | None, traceback: TracebackType | None
    ) -> None:
        self.close()

    def check(self) -> None:
        self._poke(_Reason.URGENT)

    def close(self) -> None:
        with self._condition:
            if self._closed:
                return
            self._closed = True
            old, self._notices = self._notices, None
            self._condition.notify_all()
        _stop(old)

    def _next(self) -> WatchEvent | None:
        """One step (spec 6.11 "The loop"): the next event, or None once the watch is closed. One thread at a time."""
        if self._sent is None:
            if self._closed:
                return None
            first = self._load()
            if self._closed:
                return None
            self._last = first.answers
            self._start_notices(first.answers)
            self._sent = _event_of(first)
            return self._sent
        previous_look: tuple[Answer, ...] | None = None
        # Look at once, then on each reason to look (a check, a notice, the clock) until an event goes out.
        reason = self._take_reason()
        while True:
            if self._closed:
                return None
            look = look_again(self._source, self._last)
            if self._closed:
                return None
            if look == self._last:
                previous_look = None
            elif reason is _Reason.URGENT or look == previous_look:
                previous_look = None
                result = self._load()
                if self._closed:
                    return None
                self._last = result.answers
                self._start_notices(result.answers)
                event = _changed(self._sent, result)
                if event is not None:
                    self._sent = event
                    return event
            else:
                previous_look = look
            reason = self._next_reason()

    def _poke(self, reason: _Reason) -> None:
        with self._condition:
            if self._closed:
                return
            if self._reason is None or reason > self._reason:
                self._reason = reason
            self._condition.notify_all()

    def _take_reason(self) -> _Reason:
        """The reason that came while the watch was busy (a check, a notice), or the clock's."""
        with self._condition:
            return self._take_reason_held()

    def _take_reason_held(self) -> _Reason:
        reason = self._reason if self._reason is not None else _Reason.TIMER
        self._reason = None
        return reason

    def _next_reason(self) -> _Reason:
        """Wait for a check, a notice, close, or check seconds since the last look; return why."""
        with self._condition:
            if self._reason is None and not self._closed:
                _wait(self._condition, self._check_seconds)
            return self._take_reason_held()

    def _start_notices(self, answers: tuple[Answer, ...]) -> None:
        """Start the notices for what the last load asked, then close the old ones (no change falls between them); a
        failure only leaves the clock (spec 4.4)."""
        if self._change_notices is None or self._closed:
            return
        notices = _Notices()

        def notify(kind: NoticeKind) -> None:
            if notices.active:
                self._poke(_Reason.URGENT if kind == NoticeKind.FINISHED else _Reason.CHANGED)

        # Notices only make a look come sooner: the clock is the guarantee (spec 4.4, 6.11).
        with contextlib.suppress(Exception):
            notices.handle = self._change_notices.start(_targets_of(answers), notify)
        with self._condition:
            if self._closed:  # closed while it started: the new notices go too
                old = notices
            else:
                old, self._notices = self._notices, notices
        _stop(old)


def _stop(notices: _Notices | None) -> None:
    """Stop listening to one start of the notices and close it; a failure is not reported (spec 4.4)."""
    if notices is None:
        return
    notices.active = False
    if notices.handle is not None:
        with contextlib.suppress(Exception):
            notices.handle.close()


def _event_of(result: LoadResult) -> WatchEvent:
    """The event a load's result is: loaded, or unreadable when the load failed with a read error."""
    if result.graph is not None:
        return LoadedEvent(result.graph)
    assert result.error is not None, "a load gives a graph or a read error"
    return UnreadableEvent(result.error)


def _changed(sent: WatchEvent, result: LoadResult) -> WatchEvent | None:
    """The event to send after a load, or None when the state is the last event's: loaded after loaded only when the
    answers differ (compared exactly, not by version); unreadable never twice in a row; loaded after unreadable
    always."""
    if isinstance(sent, LoadedEvent) and result.graph is not None:
        return None if sent.graph._answers == result.answers else _event_of(result)
    if isinstance(sent, UnreadableEvent) and result.graph is None:
        return None
    return _event_of(result)


def _targets_of(answers: tuple[Answer, ...]) -> NoticeTargets:
    """What a change notices adapter watches: every path the load read and every spec it resolved, in order."""
    return NoticeTargets(
        tuple(a.path for a in answers if isinstance(a, ReadAnswer)),
        tuple(WatchedSpec(a.spec, a.parent_path) for a in answers if isinstance(a, ResolveAnswer)),
    )


# Made by Processor.watch_each only: runs the watch on one knobly thread (a daemon, so a watcher never closed does not
# keep the program alive) and calls the listener with each event. Its docs are the schema's (knobly._docs).
@final
class Watcher(api.Watcher):
    __slots__ = ("_error", "_listener", "_thread", "_watch")

    def __init__(self, watch: Watch, listener: WatchListener) -> None:
        self._watch = watch
        self._listener = listener
        self._error: BaseException | None = None
        self._thread = threading.Thread(target=self._run, name="knobly-watch", daemon=True)
        self._thread.start()

    def _run(self) -> None:
        try:
            for event in self._watch:
                self._listener(event)
        except BaseException as error:  # the listener's own error ends the watcher; join raises it
            self._error = error
        finally:
            self._watch.close()

    def check(self) -> None:
        self._watch.check()

    def close(self) -> None:
        # Only asks: from inside the listener, the listener's call returns, then the thread ends. Never joins.
        self._watch.close()

    # Its doc is the schema's. The binding adds ``timeout`` (seconds), as Thread.join has: TimeoutError when the watcher
    # has not ended by then, as Future.result raises (spec/contract.md 6). From inside the listener it raises
    # RuntimeError, since the watcher would wait for itself.
    def join(self, timeout: float | None = None) -> None:
        if threading.current_thread() is self._thread:
            raise RuntimeError("Watcher.join() called from inside its listener would wait for itself; call close()")
        self._thread.join(timeout)
        if self._thread.is_alive():
            raise TimeoutError(f"the watcher has not ended after {timeout} seconds")
        if self._error is not None:
            raise self._error
