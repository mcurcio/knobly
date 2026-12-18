"""``knobly.files.file_notices()`` on real files (spec 4.4): an in-place write notifies; a save by rename into place is
finished; a new glob match is changed when created and finished when closed; a delete and a rename away from a name of
interest are only changed (the middle of a save, never its end); a start that fails part way leaves no thread
running; a missing directory starts quietly; a watch over ``file_source`` with ``file_notices`` hands over a save;
and without ``watchdog`` it raises ImportError naming the extra. Each test waits for the notice itself, never a clock.
Skipped where ``watchdog`` (the extra ``knobly[watch]``) is not installed. Mirrors ts/src/node-notices.test.ts."""

from __future__ import annotations

import os
import queue
import sys
import threading
from collections.abc import Callable
from pathlib import Path

import pytest

import knobly as vl
from knobly import written
from knobly.files import file_notices, file_source

TIMEOUT = 10


def first_notice(targets: vl.NoticeTargets, change: Callable[[], object]) -> vl.NoticeKind:
    """Start notices for ``targets``, run ``change``, and return the first notice's kind."""
    pytest.importorskip("watchdog")
    kinds: queue.Queue[vl.NoticeKind] = queue.Queue()
    handle = file_notices().start(targets, kinds.put)
    try:
        change()
        return kinds.get(timeout=TIMEOUT)
    finally:
        handle.close()


def test_it_notifies_for_a_file_written_in_place(tmp_path: Path) -> None:
    main = tmp_path / "main.conf"
    main.write_text("x 1;\n")
    targets = vl.NoticeTargets((str(main),), (vl.WatchedSpec(str(main), ""),))
    assert first_notice(targets, lambda: main.write_text("x 2;\n")) in (vl.NoticeKind.CHANGED, vl.NoticeKind.FINISHED)


def notices_until_finished(targets: vl.NoticeTargets, change: Callable[[], object]) -> list[vl.NoticeKind]:
    """Start notices for ``targets``, run ``change``, and return every notice's kind up to the first "finished"."""
    pytest.importorskip("watchdog")
    kinds: queue.Queue[vl.NoticeKind] = queue.Queue()
    handle = file_notices().start(targets, kinds.put)
    try:
        change()
        seen = [kinds.get(timeout=TIMEOUT)]
        while seen[-1] != vl.NoticeKind.FINISHED:
            seen.append(kinds.get(timeout=TIMEOUT))
        return seen
    finally:
        handle.close()


def test_a_save_by_rename_into_place_is_finished(tmp_path: Path) -> None:
    main = tmp_path / "main.conf"
    main.write_text("x 1;\n")
    staged = tmp_path / "main.conf.tmp"

    def save() -> None:
        staged.write_text("x 3;\n")
        os.replace(staged, main)

    assert first_notice(vl.NoticeTargets((str(main),), ()), save) == vl.NoticeKind.FINISHED


def test_a_new_file_a_glob_matches_is_changed_when_created_and_finished_when_closed(tmp_path: Path) -> None:
    (tmp_path / "parts").mkdir()
    targets = vl.NoticeTargets((), (vl.WatchedSpec("parts/*.conf", str(tmp_path / "main.conf")),))
    new = tmp_path / "parts" / "new.conf"
    kinds = notices_until_finished(targets, lambda: new.write_text("n;\n"))
    assert kinds[0] == vl.NoticeKind.CHANGED  # created, still empty: the middle of a save
    assert kinds[-1] == vl.NoticeKind.FINISHED


def test_a_delete_of_a_file_of_interest_is_only_changed(tmp_path: Path) -> None:
    main = tmp_path / "main.conf"
    main.write_text("x 1;\n")
    assert first_notice(vl.NoticeTargets((str(main),), ()), main.unlink) == vl.NoticeKind.CHANGED


def test_a_rename_away_from_a_name_of_interest_is_only_changed(tmp_path: Path) -> None:
    main = tmp_path / "main.conf"
    main.write_text("x 1;\n")

    def rename_away() -> None:  # the first half of a save that moves the old file aside (vim's backup)
        os.replace(main, tmp_path / "main.conf~")

    assert first_notice(vl.NoticeTargets((str(main),), ()), rename_away) == vl.NoticeKind.CHANGED


def test_a_start_that_fails_part_way_leaves_no_thread_running(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    pytest.importorskip("watchdog")
    # Several directories that can be watched and one that cannot (gone after the check): the observer starts the
    # watchable ones, in no set order, before the missing one fails. A failed start stops every one it started.
    reads = []
    for n in range(5):
        (tmp_path / f"d{n}").mkdir()
        reads.append(str(tmp_path / f"d{n}" / "a.conf"))
    reads.append(str(tmp_path / "gone" / "a.conf"))
    monkeypatch.setattr(os.path, "isdir", lambda path: True)
    before = threading.active_count()
    for _ in range(6):
        with pytest.raises(OSError):
            file_notices().start(vl.NoticeTargets(tuple(reads), ()), lambda kind: None)
    monkeypatch.undo()
    assert threading.active_count() == before


def test_it_starts_quietly_for_a_directory_that_does_not_exist(tmp_path: Path) -> None:
    pytest.importorskip("watchdog")
    file_notices().start(vl.NoticeTargets((str(tmp_path / "missing" / "a.conf"),), ()), lambda kind: None).close()


def test_it_drives_a_watch_over_the_file_source_a_save_is_handed_over(tmp_path: Path) -> None:
    pytest.importorskip("watchdog")
    main = tmp_path / "main.conf"
    main.write_text("x 1;\n")
    # A short clock too, as on a platform whose notices never say a write finished the two looks carry it.
    with written.Processor(source=file_source()).watch(str(main), notices=file_notices(), check_seconds=0.05) as watch:
        events = iter(watch)
        assert isinstance(next(events), written.LoadedEvent)
        main.write_text("x 9;\n")
        event = next(events)
        assert isinstance(event, written.LoadedEvent)
        assert event.graph.root.text == "x 9;\n"


def test_without_watchdog_it_raises_import_error_naming_the_extra(monkeypatch: pytest.MonkeyPatch) -> None:
    for name in [n for n in sys.modules if n == "watchdog" or n.startswith("watchdog.")] + ["watchdog"]:
        monkeypatch.setitem(sys.modules, name, None)  # None: Python's own mark for a module that cannot be imported
    monkeypatch.delitem(sys.modules, "knobly._file_notices", raising=False)
    with pytest.raises(ImportError, match=r"knobly\[watch\]"):
        file_notices()
