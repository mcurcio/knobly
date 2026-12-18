"""knobly: a configuration language defined by one grammar (grammar/Knobly.g4). One namespace per layer:
this package root holds the shared and io names (positions, places, origins, diagnostics,
the error tree, config text, the document source and writer ports, the change notices port and the in-memory adapters);
``knobly.syntax`` the lossless syntax tree (``parse``); ``knobly.written`` the config as written (the low
level: ``Processor.load`` returns a ``DocumentGraph`` of editable documents, read further with ``graph.read()`` and
saved back with ``graph.save(writer)``); ``knobly.rendered`` the rendered tree (``render(graph)``: variables,
snippets and included files expanded into directives a program reads). The core does no I/O: ``knobly.files``
gives a filesystem source and writer, ``knobly.include`` the include extension."""

# Every public signature is generated from spec/schema/api.json (knobly._api); each module's __all__ equals the
# generated PUBLIC_NAMES for it (tests/test_api_names.py).

from knobly import _docs
from knobly._api.codes import DiagnosticCode
from knobly._api.errors import (
    BadTextError,
    DetachedError,
    DiagnosticError,
    KnoblyError,
    LostUpdateError,
    ReadError,
    SaveError,
)
from knobly._api.io import (
    ChangeNotices,
    DocumentSource,
    DocumentWriter,
    FileWrite,
    LoadContext,
    NoticeHandle,
    NoticeTargets,
    Notify,
    WatchedSpec,
)
from knobly._api.kinds import NoticeKind, PlaceKind, Severity, StepKind
from knobly._api.limits import PROGRAM_CODE
from knobly._api.shared import (
    Block,
    ConfigText,
    DirectiveOrigin,
    Locatable,
    Origin,
    ProgramCode,
    SourcePosition,
    SourceSpan,
)
from knobly._diagnostics import Diagnostic
from knobly._origin import Override, Place, Step
from knobly._report import Collecting, Diagnostics, LocatedDiagnostic
from knobly._source import check_lost_updates, memory_source, memory_writer
from knobly._text import quote, text

__all__ = [
    "PROGRAM_CODE",
    "BadTextError",
    "Block",
    "ChangeNotices",
    "Collecting",
    "ConfigText",
    "DetachedError",
    "Diagnostic",
    "DiagnosticCode",
    "DiagnosticError",
    "Diagnostics",
    "DirectiveOrigin",
    "DocumentSource",
    "DocumentWriter",
    "FileWrite",
    "KnoblyError",
    "LoadContext",
    "Locatable",
    "LocatedDiagnostic",
    "LostUpdateError",
    "NoticeHandle",
    "NoticeKind",
    "NoticeTargets",
    "Notify",
    "Origin",
    "Override",
    "Place",
    "PlaceKind",
    "ProgramCode",
    "ReadError",
    "SaveError",
    "Severity",
    "SourcePosition",
    "SourceSpan",
    "Step",
    "StepKind",
    "WatchedSpec",
    "check_lost_updates",
    "memory_source",
    "memory_writer",
    "quote",
    "text",
]

_docs.document(__name__)
