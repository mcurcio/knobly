"""The answers a load got from its document source (spec 6.11): every ``resolve`` and ``read`` it made, in the order it
asked, each with what the source answered. They are the graph's ``version`` (a SHA-256 of their encoding) and what a
watch's look asks again: the look re-asks each question and compares the answers, so a change shows through any
source. Private; a port of ts/src/written/answers.ts."""

from __future__ import annotations

import hashlib
from collections.abc import Iterable, Sequence
from dataclasses import dataclass

from knobly._api.io import DocumentSource, LoadContext
from knobly._text import port_text, port_texts


@dataclass(frozen=True, slots=True)
class ResolveAnswer:
    """One ``resolve (spec, context)`` and its answer: the paths sorted by code point, or None when it failed."""

    spec: str
    parent_path: str
    paths: tuple[str, ...] | None


@dataclass(frozen=True, slots=True)
class ReadAnswer:
    """One ``read (path)`` and its answer: the text, or None when it failed (a failure's message is not kept)."""

    path: str
    text: str | None


Answer = ResolveAnswer | ReadAnswer
"""One question a load asked its source, with the answer. Two lists of answers are compared with ``==``: exactly,
never by hash."""


def resolve_through(source: DocumentSource, spec: str, parent_path: str) -> tuple[str, ...] | Exception:
    """One ``resolve`` through the source, its result checked (spec 4.1): the paths as the source gave them, or the
    exception it raised (or the TypeError for a result of the wrong type). Never raises an ``Exception``."""
    try:
        return port_texts(source.resolve(spec, LoadContext(parent_path)), port="resolve()")
    except Exception as error:
        return error


def read_through(source: DocumentSource, path: str) -> str | Exception:
    """One ``read`` through the source, its result checked (spec 4.1): the text, or the exception it raised (or the
    TypeError for a result of the wrong type). Never raises an ``Exception``."""
    try:
        return port_text(source.read(path), port="read()")
    except Exception as error:
        return error


def resolve_answer(spec: str, parent_path: str, outcome: tuple[str, ...] | Exception) -> ResolveAnswer:
    """The answer a resolve outcome gives: its paths sorted by code point (a source may list them in any order), or
    failed."""
    return ResolveAnswer(spec, parent_path, None if isinstance(outcome, Exception) else tuple(sorted(outcome)))


def read_answer(path: str, outcome: str | Exception) -> ReadAnswer:
    """The answer a read outcome gives: its text, or failed."""
    return ReadAnswer(path, None if isinstance(outcome, Exception) else outcome)


def look_again(source: DocumentSource, answers: Iterable[Answer]) -> tuple[Answer, ...]:
    """The look (spec 6.11): ask the source each question again, in order, and return its answers now. A source that
    raises, or answers with the wrong type, gives "failed", as at load."""
    return tuple(
        resolve_answer(a.spec, a.parent_path, resolve_through(source, a.spec, a.parent_path))
        if isinstance(a, ResolveAnswer)
        else read_answer(a.path, read_through(source, a.path))
        for a in answers
    )


def version_of(answers: Sequence[Answer]) -> str:
    """The version of a load (spec 6.11): the SHA-256, as 64 lowercase hex digits, of ``encode_answers(answers)``."""
    return hashlib.sha256(encode_answers(answers)).hexdigest()


def encode_answers(answers: Iterable[Answer]) -> bytes:
    """The byte encoding the version hashes (spec 6.11), answers in order. Per resolve: ``R``, the spec, the parent
    path, then ``F`` (failed) or ``P``, the count of paths and each path. Per read: ``D``, the path, then ``F`` or
    ``T`` and the text. A count is an unsigned 64-bit big-endian number; a text is its UTF-8 byte length so written,
    then its UTF-8 bytes, a lone surrogate written as U+FFFD (as TypeScript's ``TextEncoder`` writes it)."""
    out = bytearray()
    for answer in answers:
        if isinstance(answer, ResolveAnswer):
            out += b"R" + _text(answer.spec) + _text(answer.parent_path)
            if answer.paths is None:
                out += b"F"
            else:
                out += b"P" + _count(len(answer.paths))
                for path in answer.paths:
                    out += _text(path)
        else:
            out += b"D" + _text(answer.path)
            out += b"F" if answer.text is None else b"T" + _text(answer.text)
    return bytes(out)


def _count(n: int) -> bytes:
    return n.to_bytes(8, "big")


def _text(value: str) -> bytes:
    try:
        utf8 = value.encode("utf-8")
    except UnicodeEncodeError:  # a lone surrogate: Python's own "replace" would write "?", not U+FFFD
        utf8 = "".join("\ufffd" if "\ud800" <= c <= "\udfff" else c for c in value).encode("utf-8")
    return _count(len(utf8)) + utf8
