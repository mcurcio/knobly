"""The read loop (round 12 slices.md S1; D12, D26, D-S1-3): read the root, then whatever the binding names as unread,
until nothing new is named. It takes the first unread edge in walk order each time, so files are read in the order
PR 3's expansion read them (depth first), each path once (R21), and a rejection is kept, never retried. Private; a
port of ts/src/written/read.ts."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from typing import TYPE_CHECKING

from knobly._api.errors import ReadError
from knobly._api.io import DocumentSource
from knobly._api.shared import ConfigText
from knobly.written import _answers, _bind, _graph
from knobly.written._answers import Answer
from knobly.written._model import DocumentGraph

if TYPE_CHECKING:
    from knobly._api.written import Extension


@dataclass(frozen=True, slots=True)
class LoadResult:
    """What one load gave: the graph, or the read error that ended it; with the answers it got either way (spec
    6.11: a failed load keeps them, so a watch's look sees the root come back)."""

    answers: tuple[Answer, ...]
    graph: DocumentGraph | None
    error: ReadError | None


def load_recorded(
    source: DocumentSource, extensions: Mapping[str, Extension], path: str, overrides: Mapping[str, ConfigText]
) -> LoadResult:
    """Read the root file at ``path`` (resolved through the source, as an included file's spec is, F1-04) and every
    file its include lines name, recording each question asked the source and its answer, in order (spec 6.2, 6.11).
    Checks the overrides first (``_graph.check_overrides``, which raises). A load the root ends (the source fails,
    finds no file, finds more than one, or returns anything but a tuple of str from ``resolve`` or a str from
    ``read``) gives a ReadError (``paths``: the root path) with the answers got so far; otherwise the graph, its
    version fixed from its answers."""
    graph = DocumentGraph(source, extensions, overrides)
    answers: list[Answer] = []

    def fail(reason: object, cause: Exception | None = None) -> LoadResult:
        error = ReadError(f"cannot read the root file {path}: {reason}", [path])
        error.__cause__ = cause
        return LoadResult(tuple(answers), None, error)

    paths = _answers.resolve_through(source, path, "")
    answers.append(_answers.resolve_answer(path, "", paths))
    if isinstance(paths, Exception):
        return fail(paths, paths)
    if len(paths) != 1:
        return fail("no such file" if not paths else f"it names {len(paths)} files")
    text = _answers.read_through(source, paths[0])
    answers.append(_answers.read_answer(paths[0], text))
    if isinstance(text, Exception):
        return fail(text, text)
    _graph.record_read(graph, paths[0], text)
    read_unread(graph, answers)
    _graph.loaded(graph, tuple(answers))
    return LoadResult(tuple(answers), graph, None)


def read_unread(graph: DocumentGraph, answers: list[Answer] | None = None) -> list[str]:
    """Resolve and read what ``graph.unread()`` names through the graph's source, until nothing new is named. Returns
    the paths read, in read order. A source's result that is not a tuple of str (``resolve``) or a str (``read``) is
    its failure, as a raise is: E3004 at the extension line. During a load, ``answers`` takes each question asked and
    its answer (spec 6.11); a later ``graph.read()`` records none."""
    source = graph._source
    read: list[str] = []
    while True:
        binding = _graph.binding(graph)
        if not binding.unread:
            return read
        need = binding.need_of(binding.unread[0])
        if isinstance(need, _bind.ResolveNeed):
            for spec in need.specs:
                if (need.parent_path, spec) in graph._resolutions:
                    continue
                paths = _answers.resolve_through(source, spec, need.parent_path)
                if answers is not None:
                    answers.append(_answers.resolve_answer(spec, need.parent_path, paths))
                _graph.record_resolved(graph, need.parent_path, spec, paths)
                # Expansion stops at the first spec that fails: the later ones are not resolved (PR 3's order).
                if isinstance(paths, Exception) or not paths:
                    break
            continue
        assert need is not None, "an unread edge without a need"
        for path in need.paths:
            if path in graph._documents or path in graph._failed:
                continue
            text = _answers.read_through(source, path)
            if answers is not None:
                answers.append(_answers.read_answer(path, text))
            _graph.record_read(graph, path, text)
            if isinstance(text, Exception):
                break
            read.append(path)
