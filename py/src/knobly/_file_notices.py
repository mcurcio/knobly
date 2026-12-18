"""``file_notices()``'s adapter (spec 4.4): change notices from the local filesystem through ``watchdog``'s
``Observer`` (inotify, FSEvents, kqueue or ReadDirectoryChangesW, whichever the platform has). Imported only by
``knobly.files.file_notices``, which turns a missing ``watchdog`` into an ImportError naming the extra
``knobly[watch]``. Private; TypeScript's is ``fileNotices`` in ts/src/node.ts."""

from __future__ import annotations

import os
import re
import threading
from dataclasses import dataclass, field

from watchdog.events import (
    EVENT_TYPE_CLOSED,
    EVENT_TYPE_CREATED,
    EVENT_TYPE_DELETED,
    EVENT_TYPE_EVENTS_LOST,
    EVENT_TYPE_MODIFIED,
    EVENT_TYPE_MOVED,
    FileSystemEvent,
    FileSystemEventHandler,
)
from watchdog.observers import Observer
from watchdog.observers.api import BaseObserver

from knobly._api.io import NoticeHandle, NoticeTargets, Notify
from knobly._api.kinds import NoticeKind
from knobly._glob import glob_pattern, has_glob
from knobly.files import spec_path

# What each watchdog event says (spec 4.4): a write finished (closed after writing; a move into a name of interest,
# judged by its destination in _Handler) or something changed while its writer may still be writing (modified,
# created, deleted, or moved away: the middle of a save, never its end). Others (opened, closed without writing, a
# metadata change) say nothing about the text.
_KINDS = {
    EVENT_TYPE_CLOSED: NoticeKind.FINISHED,
    EVENT_TYPE_MOVED: NoticeKind.FINISHED,
    EVENT_TYPE_CREATED: NoticeKind.CHANGED,
    EVENT_TYPE_DELETED: NoticeKind.CHANGED,
    EVENT_TYPE_MODIFIED: NoticeKind.CHANGED,
}


@dataclass
class _Interest:
    """The names of interest in one directory: files named outright, and glob patterns."""

    names: set[str] = field(default_factory=set)
    patterns: list[re.Pattern[str]] = field(default_factory=list)

    def matches(self, name: str) -> bool:
        return name in self.names or any(p.fullmatch(name) is not None for p in self.patterns)


class FileNotices:
    __slots__ = ()

    def start(self, targets: NoticeTargets, notify: Notify, /) -> NoticeHandle:
        interest: dict[str, _Interest] = {}
        for path in targets.reads:
            directory, name = os.path.split(os.path.abspath(path))
            interest.setdefault(directory, _Interest()).names.add(name)
        for watched in targets.specs:
            # The file source's own rule (knobly.files): the spec joined to the directory of its parent path.
            directory, name = os.path.split(os.path.abspath(spec_path(watched.spec, watched.parent_path)))
            entry = interest.setdefault(directory, _Interest())
            if has_glob(name):
                entry.patterns.append(glob_pattern(name))
            else:
                entry.names.add(name)
        observer: BaseObserver = Observer()
        handler = _Handler(interest, notify)
        for directory in interest:
            # A missing directory gives no notices: the watch looks every check seconds anyway (spec 4.4). One that
            # cannot be watched otherwise makes start raise, which the watch ignores the same way.
            if os.path.isdir(directory):
                observer.schedule(handler, directory, recursive=False)
        try:
            observer.start()
        except BaseException:
            # The observer starts its emitters one at a time; when one fails, those already started would run on
            # (and the watch starts notices after every load). Stopping the observer stops and joins them.
            observer.stop()
            raise
        return _Handle(observer)


class _Handler(FileSystemEventHandler):
    def __init__(self, interest: dict[str, _Interest], notify: Notify) -> None:
        super().__init__()
        self._interest = interest
        self._notify = notify

    def on_any_event(self, event: FileSystemEvent) -> None:
        if event.event_type == EVENT_TYPE_EVENTS_LOST:  # the platform's queue overflowed: anything may have changed
            self._notify(NoticeKind.CHANGED)
            return
        kind = _KINDS.get(event.event_type)
        if kind is None or event.is_directory:
            return
        if event.event_type == EVENT_TYPE_MOVED:
            # Judged by its destination: renamed into a name of interest is a finished save; renamed away from one
            # only changed it (as a delete does).
            if event.dest_path and self._of_interest(os.fsdecode(event.dest_path)):
                self._notify(NoticeKind.FINISHED)
            elif self._of_interest(os.fsdecode(event.src_path)):
                self._notify(NoticeKind.CHANGED)
            return
        if self._of_interest(os.fsdecode(event.src_path)):
            self._notify(kind)

    def _of_interest(self, path: str) -> bool:
        directory, name = os.path.split(path)
        entry = self._interest.get(directory)
        return entry is not None and entry.matches(name)


class _Handle:
    __slots__ = ("_observer",)

    def __init__(self, observer: BaseObserver) -> None:
        self._observer = observer

    def close(self) -> None:
        self._observer.stop()
        if threading.current_thread() is not self._observer:  # never wait for itself (a close from a notify)
            self._observer.join()
