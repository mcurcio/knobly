"""The processor (spec 6.2; round 12 design.md §6). A ``Processor`` is made once with its document source and
extensions (as ``jinja2.Environment`` is made with its loader and extensions); ``load`` reads a root file and
everything it includes into a document graph (the files as written), synchronously, and ``watch`` (and
``watch_each``, which runs one for the program) loads it again each time its files change (spec 6.11). Loading and
watching are its only operations (spec 6.2 rule 1): every later one is a method on what it returned (``graph.read()``,
``graph.save(writer)``), and the rendered layer builds on the graph (``knobly.rendered.render(graph)``)."""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import final

from knobly._api import written as api
from knobly._api.io import ChangeNotices, DocumentSource
from knobly._api.limits import RESERVED
from knobly._api.shared import ConfigText
from knobly._api.written import Extension, WatchListener
from knobly._text import require_text
from knobly.written import _names
from knobly.written._model import DocumentGraph
from knobly.written._watch import Watch, Watcher, check_seconds_of


@final
class Processor(api.Processor):
    __slots__ = ("_extensions", "_source")

    def __init__(self, *, source: DocumentSource, extensions: Sequence[Extension] | None = None) -> None:
        self._source = source
        self._extensions: dict[str, Extension] = {}
        for extension in extensions or ():
            given = require_text(extension.directive, member="Processor", parameter="directive")
            name = _names.directive_name(given, member="Processor")
            if name in RESERVED or name in self._extensions:
                raise ValueError(f"extension directive name taken: {name!r}")
            self._extensions[name] = extension

    def load(self, path: str, *, overrides: Mapping[str, ConfigText] | None = None) -> DocumentGraph:
        from knobly.written import _read

        result = _read.load_recorded(self._source, self._extensions, path, overrides or {})
        if result.graph is None:
            assert result.error is not None, "a load gives a graph or a read error"
            raise result.error
        return result.graph

    def watch(
        self,
        root: str,
        /,
        *,
        overrides: Mapping[str, ConfigText] | None = None,
        check_seconds: float | None = 0.5,
        notices: ChangeNotices | None = None,
    ) -> Watch:
        return self._watch("watch", root, overrides, check_seconds, notices)

    def watch_each(
        self,
        root: str,
        on_event: WatchListener,
        /,
        *,
        overrides: Mapping[str, ConfigText] | None = None,
        check_seconds: float | None = 0.5,
        notices: ChangeNotices | None = None,
    ) -> Watcher:
        return Watcher(self._watch("watch_each", root, overrides, check_seconds, notices), on_event)

    def _watch(
        self,
        member: str,
        root: object,
        overrides: Mapping[str, ConfigText] | None,
        check_seconds: object,
        notices: ChangeNotices | None,
    ) -> Watch:
        """A watch, its arguments checked now, before anything is read (spec 6.2): what ``load`` raises for the
        overrides, TypeError for a root that is not a str, ValueError for check seconds that are not a finite number
        above 0. Its overrides are its own copy, checked once."""
        from knobly.written import _graph, _read

        path = require_text(root, member=member, parameter="root")
        own = dict(overrides or {})
        _graph.check_overrides(own, member=member)
        seconds = check_seconds_of(check_seconds)
        source, extensions = self._source, self._extensions
        return Watch(lambda: _read.load_recorded(source, extensions, path, own), source, seconds, notices)
