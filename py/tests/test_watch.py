"""The watch (spec 6.11): graph.version against the shared cases, every row of the events table, the two-looks rule,
notices, check, close (from another thread too), the watch's own errors and the callback form. Driven by ``check()``,
a fake notices adapter over a memory source and a fake clock (the watch's one wait, patched): no test sleeps. Each
"no event" is asserted once the stepping thread is back in its wait, so it is decided, not timed. Mirrors
ts/src/written/watch.test.ts."""

from __future__ import annotations

import json
import threading
from collections.abc import Callable, Iterator, Mapping, MutableMapping
from concurrent.futures import Future
from pathlib import Path
from typing import Any

import pytest

import knobly as vl
from knobly import written
from knobly.include import include
from knobly.written import _answers, _watch
from knobly.written._answers import Answer, read_answer, resolve_answer, version_of

TIMEOUT = 10  # seconds: only a broken watch ever waits this long
REAL_WAIT = _watch._wait  # the watch's own clock, before the fake one below replaces it

# --- the shared version cases (conformance/watch/version.json) -------------------------------------------------------

FIXTURE = json.loads(
    (Path(__file__).resolve().parents[2] / "conformance" / "watch" / "version.json").read_text(encoding="utf-8")
)


def answer_of(a: Mapping[str, Any]) -> Answer:
    failed = Exception("failed")
    if a["ask"] == "resolve":
        paths = a.get("paths")
        return resolve_answer(a["spec"], a["parent path"], failed if paths is None else tuple(paths))
    text = a.get("text")
    return read_answer(a["path"], failed if text is None else text)


@pytest.mark.parametrize("case", FIXTURE["loads"], ids=lambda c: c["name"])
def test_a_load_records_its_answers_in_order_and_its_version(case: Mapping[str, Any]) -> None:
    extensions = [include() for name in case["extensions"] if name == "include"]
    assert len(extensions) == len(case["extensions"])
    graph = written.Processor(source=vl.memory_source(dict(case["files"])), extensions=extensions).load(case["root"])
    assert graph._answers == tuple(answer_of(a) for a in case["answers"])
    assert graph.version == case["version"]


@pytest.mark.parametrize("case", FIXTURE["answers"], ids=lambda c: c["name"])
def test_the_answers_give_the_version(case: Mapping[str, Any]) -> None:
    assert version_of([answer_of(a) for a in case["answers"]]) == case["version"]


def test_the_version_is_the_same_for_the_same_answers_and_differs_when_one_does() -> None:
    files = {"main.conf": "x 1;\n"}
    processor = written.Processor(source=vl.memory_source(files))
    first = processor.load("main.conf")
    assert processor.load("main.conf").version == first.version
    files["main.conf"] = "x 2;\n"
    assert processor.load("main.conf").version != first.version


def test_the_version_is_fixed_at_load_edits_read_and_save_leave_it_alone() -> None:
    files = {"main.conf": "x 1;\n"}
    graph = written.Processor(source=vl.memory_source(files)).load("main.conf")
    version = graph.version
    graph.root.replace_with_text(vl.text("x 2;\n"))
    graph.read()
    graph.save(vl.memory_writer(files))
    assert files["main.conf"] == "x 2;\n"
    assert graph.version == version


def test_the_version_is_computed_on_first_read_once_and_a_late_read_gives_the_loads(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    files = {"main.conf": "x 1;\n"}
    expected = written.Processor(source=vl.memory_source(dict(files))).load("main.conf").version
    calls: list[int] = []
    real = _answers.version_of

    def counting(answers: Any) -> str:
        calls.append(1)
        return real(answers)

    monkeypatch.setattr(_answers, "version_of", counting)
    graph = written.Processor(source=vl.memory_source(files)).load("main.conf")
    assert calls == []  # a plain load hashes nothing
    graph.root.replace_with_text(vl.text("x 2;\n"))
    graph.read()
    graph.save(vl.memory_writer(files))
    assert graph.version == expected  # read first after the edits: still the load's
    assert graph.version == expected
    assert calls == [1]


def test_the_version_is_sha256_over_the_encoding() -> None:
    # NIST's SHA-256 of the empty message: a load that asked nothing (hashlib is the hash; the encoding is ours).
    assert version_of([]) == "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    assert _answers.encode_answers([read_answer("a", "\ud800")]) == (
        b"D" + (1).to_bytes(8, "big") + b"a" + b"T" + (3).to_bytes(8, "big") + "\ufffd".encode()
    )


# --- the fakes --------------------------------------------------------------------------------------------------------


class FakeClock:
    """The watch's clock (``_watch._wait``), patched: a wait ends only on a notify (a check, a notice, close) or
    ``tick()``. ``idle(n)`` returns once the stepping thread has entered its n-th wait."""

    def __init__(self) -> None:
        self._lock = threading.Condition()
        self.waits = 0
        self.condition: threading.Condition | None = None

    def wait(self, condition: threading.Condition, seconds: float) -> None:
        self.condition = condition
        with self._lock:
            self.waits += 1
            self._lock.notify_all()
        condition.wait()  # the caller holds it; released atomically, so a notify after idle() is never lost

    def idle(self, n: int) -> None:
        with self._lock:
            assert self._lock.wait_for(lambda: self.waits >= n, TIMEOUT), f"the watch never waited {n} times"

    def tick(self) -> None:
        """Check seconds have passed: wake the waiting step with no reason, as its own clock would."""
        assert self.condition is not None
        with self.condition:
            self.condition.notify_all()


@pytest.fixture(autouse=True)
def clock(monkeypatch: pytest.MonkeyPatch) -> FakeClock:
    fake = FakeClock()
    monkeypatch.setattr(_watch, "_wait", fake.wait)
    return fake


class Start:
    def __init__(self, targets: vl.NoticeTargets, notify: vl.Notify, previous_closed: bool | None) -> None:
        self.targets = targets
        self.notify = notify
        self.closed = False
        self.previous_closed_at_start = previous_closed

    def close(self) -> None:
        self.closed = True


class FakeNotices:
    """A change notices adapter the test drives: each start is recorded, with whether the one before was closed."""

    def __init__(self, failing: bool = False) -> None:
        self.starts: list[Start] = []
        self.failing = failing

    def start(self, targets: vl.NoticeTargets, notify: vl.Notify, /) -> vl.NoticeHandle:
        if self.failing:
            raise OSError("no notices here")
        start = Start(targets, notify, self.starts[-1].closed if self.starts else None)
        self.starts.append(start)
        return start

    def notify(self, kind: vl.NoticeKind) -> None:
        """Notify through the newest start."""
        self.starts[-1].notify(kind)


class CountingSource:
    """A source that counts its calls, and can hold every call until released."""

    def __init__(self, inner: vl.DocumentSource) -> None:
        self.inner = inner
        self.calls = 0
        self.open = threading.Event()
        self.open.set()
        self.held = threading.Event()

    def resolve(self, spec: str, context: vl.LoadContext, /) -> tuple[str, ...]:
        self._call()
        return self.inner.resolve(spec, context)

    def read(self, resolved_path: str, /) -> str:
        self._call()
        return self.inner.read(resolved_path)

    def _call(self) -> None:
        self.calls += 1
        if not self.open.is_set():
            self.held.set()
            assert self.open.wait(TIMEOUT)


DONE = object()  # what a step gives when the iteration ended


def step(events: Iterator[written.WatchEvent]) -> Future[object]:
    """Take the next event on another thread (a step blocks): its future gives the event, or DONE at the end."""
    future: Future[object] = Future()

    def run() -> None:
        try:
            future.set_result(next(events, DONE))
        except BaseException as error:
            future.set_exception(error)

    threading.Thread(target=run, daemon=True).start()
    return future


def loaded(event: object) -> written.DocumentGraph:
    assert isinstance(event, written.LoadedEvent), f"expected loaded, got {event!r}"
    return event.graph


@pytest.fixture
def watches() -> Iterator[list[written.Watch]]:
    made: list[written.Watch] = []
    yield made
    for watch in made:
        watch.close()


WatchOf = Callable[..., tuple[written.Watch, FakeNotices]]


@pytest.fixture
def watch_of(watches: list[written.Watch]) -> WatchOf:
    def make(
        files: MutableMapping[str, str],
        *,
        source: vl.DocumentSource | None = None,
        notices: FakeNotices | None = None,
        root: str = "main.conf",
    ) -> tuple[written.Watch, FakeNotices]:
        notices = notices or FakeNotices()
        processor = written.Processor(source=source or vl.memory_source(files), extensions=[include()])
        watch = processor.watch(root, notices=notices)
        watches.append(watch)
        return watch, notices

    return make


# --- the events table (spec 6.11) ------------------------------------------------------------------------------------


def test_the_watch_starts_loaded_with_the_first_load(watch_of: WatchOf) -> None:
    watch, _ = watch_of({"main.conf": "x 1;\n"})
    events = iter(watch)
    assert loaded(next(events)).root.text == "x 1;\n"


def test_the_watch_starts_on_a_root_it_cannot_read_unreadable_naming_the_root(watch_of: WatchOf) -> None:
    watch, _ = watch_of({})
    events = iter(watch)
    event = next(events)
    assert isinstance(event, written.UnreadableEvent)
    assert event.kind == written.WatchEventKind.UNREADABLE
    assert event.error.paths == ("main.conf",)


def test_a_file_saved_with_new_text_loaded_with_a_new_version(watch_of: WatchOf) -> None:
    files = {"main.conf": "x 1;\n"}
    watch, _ = watch_of(files)
    events = iter(watch)
    v1 = loaded(next(events)).version
    files["main.conf"] = "x 2;\n"
    watch.check()
    graph = loaded(next(events))
    assert graph.root.text == "x 2;\n"
    assert graph.version != v1


def test_a_file_saved_with_the_same_text_no_event(watch_of: WatchOf, clock: FakeClock) -> None:
    files = {"main.conf": "x 1;\n"}
    watch, _ = watch_of(files)
    events = iter(watch)
    next(events)
    pending = step(events)
    clock.idle(1)
    files["main.conf"] = "x 1;\n"
    watch.check()
    clock.idle(2)
    assert not pending.done()
    watch.close()
    assert pending.result(TIMEOUT) is DONE


def test_an_include_or_a_glob_starts_matching_a_new_file_or_stops_loaded_each_time(watch_of: WatchOf) -> None:
    files = {"main.conf": '@include "parts/*.conf";\n'}
    watch, _ = watch_of(files)
    events = iter(watch)
    v1 = loaded(next(events)).version
    files["parts/a.conf"] = "a;\n"
    watch.check()
    assert list(loaded(next(events)).documents) == ["main.conf", "parts/a.conf"]
    del files["parts/a.conf"]
    watch.check()
    v3 = loaded(next(events))
    assert list(v3.documents) == ["main.conf"]
    assert v3.version == v1


def test_the_root_deleted_then_put_back_unreadable_then_loaded_with_the_version_from_before(watch_of: WatchOf) -> None:
    files = {"main.conf": "x 1;\n"}
    watch, _ = watch_of(files)
    events = iter(watch)
    v1 = loaded(next(events)).version
    del files["main.conf"]
    watch.check()
    assert isinstance(next(events), written.UnreadableEvent)
    files["main.conf"] = "x 1;\n"
    watch.check()
    assert loaded(next(events)).version == v1


def test_the_root_unreadable_for_a_long_time_one_unreadable(watch_of: WatchOf, clock: FakeClock) -> None:
    watch, _ = watch_of({})
    events = iter(watch)
    assert isinstance(next(events), written.UnreadableEvent)
    pending = step(events)
    for n in range(1, 6):
        clock.idle(n)
        watch.check()
    clock.idle(6)
    assert not pending.done()


def test_a_root_unreadable_for_a_new_reason_still_one_unreadable_then_loaded(
    watch_of: WatchOf, clock: FakeClock
) -> None:
    files = {"a.conf": "a;\n", "b.conf": "b;\n"}
    watch, _ = watch_of(files, root="*.conf")
    events = iter(watch)
    assert isinstance(next(events), written.UnreadableEvent)  # the root names two files
    pending = step(events)
    clock.idle(1)
    files["c.conf"] = "c;\n"  # three now: the answers differ, the load is still unreadable
    watch.check()
    clock.idle(2)
    assert not pending.done()
    del files["b.conf"], files["c.conf"]
    watch.check()
    assert loaded(pending.result(TIMEOUT)).root.text == "a;\n"


def test_a_change_undone_between_the_look_and_the_load_no_event(watch_of: WatchOf, clock: FakeClock) -> None:
    files = {"main.conf": "x 1;\n"}
    inner = vl.memory_source(files)
    script: list[str] = []

    class Scripted:
        def resolve(self, spec: str, context: vl.LoadContext, /) -> tuple[str, ...]:
            return inner.resolve(spec, context)

        def read(self, resolved_path: str, /) -> str:
            return script.pop(0) if script else files["main.conf"]

    watch, _ = watch_of(files, source=Scripted())
    events = iter(watch)
    next(events)
    pending = step(events)
    clock.idle(1)
    script.append("x 2;\n")  # the look reads the save; by the load it is undone
    watch.check()
    clock.idle(2)
    assert not pending.done()


def test_a_file_saved_with_a_syntax_error_loaded_the_error_in_its_diagnostics(watch_of: WatchOf) -> None:
    files = {"main.conf": "x 1;\n"}
    watch, _ = watch_of(files)
    events = iter(watch)
    next(events)
    files["main.conf"] = "x 1\n"
    watch.check()
    assert loaded(next(events)).diagnostics


def test_the_program_busy_while_three_saves_land_one_loaded_for_the_files_as_they_are(
    watch_of: WatchOf, clock: FakeClock
) -> None:
    files = {"main.conf": "x 1;\n"}
    watch, notices = watch_of(files)
    events = iter(watch)
    next(events)
    for n in (2, 3, 4):
        files["main.conf"] = f"x {n};\n"
        notices.notify(vl.NoticeKind.FINISHED)
    assert loaded(next(events)).root.text == "x 4;\n"
    pending = step(events)
    clock.idle(1)
    assert not pending.done()


# --- when the watch loads (spec 6.11) ---------------------------------------------------------------------------------


def test_a_changed_notice_loads_only_when_two_looks_in_a_row_agree(watch_of: WatchOf, clock: FakeClock) -> None:
    files = {"main.conf": "x 1;\n"}
    watch, notices = watch_of(files)
    events = iter(watch)
    next(events)
    pending = step(events)
    clock.idle(1)  # the look on entering the step, before the change
    files["main.conf"] = "x 2;\n"
    notices.notify(vl.NoticeKind.CHANGED)
    clock.idle(2)
    assert not pending.done()  # one look saw the change; it waits for a second to agree
    notices.notify(vl.NoticeKind.CHANGED)
    assert loaded(pending.result(TIMEOUT)).root.text == "x 2;\n"


def test_a_save_caught_half_done_is_not_handed_over_when_the_next_look_differs(
    watch_of: WatchOf, clock: FakeClock
) -> None:
    files = {"main.conf": "x 1;\ny 1;\n"}
    watch, notices = watch_of(files)
    events = iter(watch)
    next(events)
    pending = step(events)
    clock.idle(1)
    files["main.conf"] = ""  # emptied before it is written
    notices.notify(vl.NoticeKind.CHANGED)
    clock.idle(2)
    files["main.conf"] = "x 2;\ny 2;\n"
    notices.notify(vl.NoticeKind.CHANGED)
    clock.idle(3)
    assert not pending.done()
    notices.notify(vl.NoticeKind.CHANGED)
    assert loaded(pending.result(TIMEOUT)).root.text == "x 2;\ny 2;\n"


def test_a_finished_notice_loads_at_once(watch_of: WatchOf) -> None:
    files = {"main.conf": "x 1;\n"}
    watch, notices = watch_of(files)
    events = iter(watch)
    next(events)
    files["main.conf"] = "x 2;\n"
    notices.notify(vl.NoticeKind.FINISHED)
    assert loaded(next(events)).root.text == "x 2;\n"


def test_check_loads_at_once_also_from_another_thread_while_a_step_waits(watch_of: WatchOf, clock: FakeClock) -> None:
    files = {"main.conf": "x 1;\n"}
    watch, _ = watch_of(files)
    events = iter(watch)
    next(events)
    pending = step(events)
    clock.idle(1)
    files["main.conf"] = "x 2;\n"
    watch.check()
    assert loaded(pending.result(TIMEOUT)).root.text == "x 2;\n"


def test_the_clock_looks_and_two_looks_that_agree_load(watch_of: WatchOf, clock: FakeClock) -> None:
    files = {"main.conf": "x 1;\n"}
    watch, _ = watch_of(files)
    events = iter(watch)
    next(events)
    pending = step(events)
    clock.idle(1)
    files["main.conf"] = "x 2;\n"
    clock.tick()  # the first look that sees the change
    clock.idle(2)
    assert not pending.done()
    clock.tick()  # the second agrees
    assert loaded(pending.result(TIMEOUT)).root.text == "x 2;\n"


def test_the_real_clock_waits_check_seconds(watches: list[written.Watch], monkeypatch: pytest.MonkeyPatch) -> None:
    seen: list[float] = []

    def wait(condition: threading.Condition, seconds: float) -> None:
        seen.append(seconds)
        condition.wait(0)

    monkeypatch.setattr(_watch, "_wait", wait)
    files = {"main.conf": "x 1;\n"}
    watch = written.Processor(source=vl.memory_source(files)).watch("main.conf", check_seconds=2)
    events = iter(watch)
    watches.append(watch)
    next(events)
    files["main.conf"] = "x 2;\n"
    assert loaded(next(events)).root.text == "x 2;\n"  # two clock looks that agree
    assert seen and set(seen) == {2.0}
    assert written.Processor(source=vl.memory_source(files)).watch("main.conf")._check_seconds == 0.5


def test_a_check_seconds_longer_than_the_platform_can_wait_still_waits_for_a_reason(
    watches: list[written.Watch], monkeypatch: pytest.MonkeyPatch
) -> None:
    waiting = threading.Event()

    def wait(condition: threading.Condition, seconds: float) -> None:
        waiting.set()  # the condition is held until the real wait releases it, so the check below comes inside it
        REAL_WAIT(condition, seconds)

    monkeypatch.setattr(_watch, "_wait", wait)
    files = {"main.conf": "x 1;\n"}
    seconds = threading.TIMEOUT_MAX * 10
    watch = written.Processor(source=vl.memory_source(files)).watch("main.conf", check_seconds=seconds)
    watches.append(watch)
    events = iter(watch)
    next(events)
    pending = step(events)
    assert waiting.wait(TIMEOUT)
    files["main.conf"] = "x 2;\n"
    watch.check()
    assert loaded(pending.result(TIMEOUT)).root.text == "x 2;\n"


def test_it_reads_nothing_until_the_first_event_is_asked_for(watch_of: WatchOf) -> None:
    source = CountingSource(vl.memory_source({"main.conf": "x 1;\n"}))
    watch, _ = watch_of({}, source=source)
    events = iter(watch)
    assert source.calls == 0
    next(events)
    assert source.calls == 2  # resolve and read the root


# --- notices (spec 4.4, 6.11) -----------------------------------------------------------------------------------------


def test_notices_start_with_what_the_last_load_asked_after_each_load_the_new_before_the_old_closes(
    watch_of: WatchOf,
) -> None:
    files = {"main.conf": '@include "a.conf";\n@include "parts/*.conf";\n', "a.conf": "a;\n"}
    watch, notices = watch_of(files)
    events = iter(watch)
    next(events)
    assert len(notices.starts) == 1
    assert notices.starts[0].targets == vl.NoticeTargets(
        ("main.conf", "a.conf"),
        (
            vl.WatchedSpec("main.conf", ""),
            vl.WatchedSpec("a.conf", "main.conf"),
            vl.WatchedSpec("parts/*.conf", "main.conf"),
        ),
    )
    files["a.conf"] = "a 2;\n"
    watch.check()
    next(events)
    assert len(notices.starts) == 2
    assert notices.starts[1].previous_closed_at_start is False
    assert notices.starts[0].closed
    watch.close()
    assert notices.starts[1].closed


def test_a_notify_from_closed_notices_is_ignored(watch_of: WatchOf, clock: FakeClock) -> None:
    files = {"main.conf": "x 1;\n"}
    watch, notices = watch_of(files)
    events = iter(watch)
    next(events)
    files["main.conf"] = "x 2;\n"
    watch.check()
    next(events)
    pending = step(events)
    clock.idle(1)
    files["main.conf"] = "x 3;\n"
    notices.starts[0].notify(vl.NoticeKind.FINISHED)
    assert watch._reason is None  # nothing woke the step
    assert not pending.done()


def test_notices_that_fail_to_start_leave_the_watch_looking(watch_of: WatchOf) -> None:
    files = {"main.conf": "x 1;\n"}
    watch, _ = watch_of(files, notices=FakeNotices(failing=True))
    events = iter(watch)
    next(events)
    files["main.conf"] = "x 2;\n"
    watch.check()
    assert loaded(next(events)).root.text == "x 2;\n"


# --- closing (spec 6.11) ----------------------------------------------------------------------------------------------


def test_close_from_another_thread_ends_a_waiting_step_at_once_and_later_steps_end_too(
    watch_of: WatchOf, clock: FakeClock
) -> None:
    watch, _ = watch_of({"main.conf": "x 1;\n"})
    events = iter(watch)
    next(events)
    pending = step(events)
    clock.idle(1)
    watch.close()
    watch.close()
    assert pending.result(TIMEOUT) is DONE
    assert next(iter(watch), DONE) is DONE
    watch.check()  # safe after close


def test_close_before_the_first_step_reads_nothing(watch_of: WatchOf) -> None:
    source = CountingSource(vl.memory_source({"main.conf": "x 1;\n"}))
    watch, _ = watch_of({}, source=source)
    events = iter(watch)
    watch.close()
    assert next(events, DONE) is DONE
    assert source.calls == 0


def test_a_load_in_progress_at_close_finishes_and_sends_nothing(watch_of: WatchOf) -> None:
    files = {"main.conf": "x 1;\n"}
    source = CountingSource(vl.memory_source(files))
    watch, _ = watch_of(files, source=source)
    events = iter(watch)
    next(events)
    files["main.conf"] = "x 2;\n"
    watch.check()
    source.open.clear()
    pending = step(events)
    assert source.held.wait(TIMEOUT)  # the look (or the load) is inside the source
    watch.close()
    source.open.set()
    assert pending.result(TIMEOUT) is DONE


def test_with_closes_the_watch_and_its_notices(watch_of: WatchOf) -> None:
    watch, notices = watch_of({"main.conf": "x 1;\n"})
    with watch as same:
        assert same is watch
        events = iter(watch)
        assert next(events).kind == written.WatchEventKind.LOADED
        assert not notices.starts[0].closed
    assert notices.starts[0].closed
    assert next(iter(watch), DONE) is DONE


def test_break_closes_the_watch_and_its_notices(watch_of: WatchOf) -> None:
    watch, notices = watch_of({"main.conf": "x 1;\n"})
    for event in watch:
        assert event.kind == written.WatchEventKind.LOADED
        break
    assert notices.starts[0].closed
    assert next(iter(watch), DONE) is DONE


# --- the watch's own errors and overrides (spec 6.2, 6.11) ------------------------------------------------------------


@pytest.mark.parametrize("seconds", [0, -1, float("nan"), float("inf"), "1", True])
def test_bad_check_seconds_is_a_misuse_error(seconds: object) -> None:
    processor = written.Processor(source=vl.memory_source({}))
    with pytest.raises(ValueError, match="check_seconds"):
        processor.watch("main.conf", check_seconds=seconds)  # type: ignore[arg-type]
    with pytest.raises(ValueError, match="check_seconds"):
        processor.watch_each("main.conf", lambda event: None, check_seconds=seconds)  # type: ignore[arg-type]


def test_watch_raises_at_once_what_load_raises_for_the_overrides() -> None:
    processor = written.Processor(source=vl.memory_source({"main.conf": "x $p;\n"}))
    with pytest.raises(ValueError):
        processor.watch("main.conf", overrides={"a-b": vl.text("1")})
    with pytest.raises(TypeError):
        processor.watch("main.conf", overrides={"p": 1})  # type: ignore[dict-item]
    with pytest.raises(vl.BadTextError):
        processor.watch("main.conf", overrides={"p": vl.text("1;")})
    with pytest.raises(TypeError):
        processor.watch(1)  # type: ignore[arg-type]


def test_each_load_takes_the_watchs_own_overrides(watches: list[written.Watch]) -> None:
    files = {"main.conf": "x $p;\n"}
    given = {"p": vl.text("1")}
    watch = written.Processor(source=vl.memory_source(files)).watch("main.conf", overrides=given)
    events = iter(watch)
    watches.append(watch)
    first = loaded(next(events))
    assert first.overrides["p"] == "1"
    first.set_override("p", vl.text("2"))  # that graph's alone
    given["p"] = vl.text("3")  # the caller's mapping, after the watch was made
    files["main.conf"] = "x $p;\ny;\n"
    watch.check()
    assert loaded(next(events)).overrides["p"] == "1"


# --- watch_each: the callback form (spec 6.11) ------------------------------------------------------------------------


def test_watch_each_calls_the_listener_on_its_thread_with_each_event_and_looks_only_between_calls(
    clock: FakeClock,
) -> None:
    files = {"main.conf": "x 1;\n"}
    source = CountingSource(vl.memory_source(files))
    seen: list[str] = []
    threads: list[threading.Thread] = []
    called = threading.Semaphore(0)
    finish = threading.Event()

    def listener(event: written.WatchEvent) -> None:
        seen.append(loaded(event).root.text)
        threads.append(threading.current_thread())
        called.release()
        assert finish.wait(TIMEOUT)
        finish.clear()

    watcher = written.Processor(source=source).watch_each("main.conf", listener)
    assert called.acquire(timeout=TIMEOUT)
    calls = source.calls
    files["main.conf"] = "x 2;\n"
    watcher.check()
    assert source.calls == calls  # no look while the listener runs
    finish.set()
    assert called.acquire(timeout=TIMEOUT)
    assert seen == ["x 1;\n", "x 2;\n"]
    assert threads[0] is threads[1] is not threading.current_thread()
    watcher.close()
    finish.set()
    watcher.join(TIMEOUT)


def test_a_listener_that_raises_ends_the_watcher_and_join_raises_it() -> None:
    notices = FakeNotices()
    boom = RuntimeError("boom")

    def listener(event: written.WatchEvent) -> None:
        raise boom

    watcher = written.Processor(source=vl.memory_source({"main.conf": "x;\n"})).watch_each(
        "main.conf", listener, notices=notices
    )
    with pytest.raises(RuntimeError) as raised:
        watcher.join(TIMEOUT)
    assert raised.value is boom
    assert notices.starts[0].closed


def test_close_from_inside_the_listener_ends_the_watcher_after_it_returns_and_join_there_refuses() -> None:
    files = {"main.conf": "x 1;\n"}
    calls = 0
    refused: list[BaseException] = []
    made = threading.Event()
    watcher: written.Watcher | None = None

    def listener(event: written.WatchEvent) -> None:
        nonlocal calls
        calls += 1
        assert made.wait(TIMEOUT) and watcher is not None
        try:
            watcher.join()
        except RuntimeError as error:
            refused.append(error)
        watcher.close()

    watcher = written.Processor(source=vl.memory_source(files)).watch_each("main.conf", listener)
    made.set()
    watcher.join(TIMEOUT)
    files["main.conf"] = "x 2;\n"
    watcher.check()
    assert calls == 1
    assert len(refused) == 1


def test_join_with_a_timeout_raises_timeout_error_while_it_runs(clock: FakeClock) -> None:
    watcher = written.Processor(source=vl.memory_source({"main.conf": "x;\n"})).watch_each(
        "main.conf", lambda event: None
    )
    clock.idle(1)
    with pytest.raises(TimeoutError):
        watcher.join(0)
    watcher.close()
    watcher.join(TIMEOUT)


def test_watch_each_raises_at_once_what_watch_raises() -> None:
    processor = written.Processor(source=vl.memory_source({}))
    with pytest.raises(ValueError):
        processor.watch_each("main.conf", lambda event: None, check_seconds=0)
    with pytest.raises(TypeError):
        processor.watch_each(None, lambda event: None)  # type: ignore[arg-type]
