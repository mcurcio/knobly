# Sample "watch_files" (examples/samples.json): watch a file on disk with the file system's own notices, and save it.
# file_notices() needs the extra knobly[watch]. The user guide includes the regions between the --8<-- markers;
# py/tests/test_examples.py runs this file in a copy of examples/fixtures/watch and compares what it prints with
# examples/expected/watch_files.txt.
# --8<-- [start:main]
from pathlib import Path

from knobly import rendered, written
from knobly.files import file_notices, file_source
from knobly.written import LoadedEvent

# --8<-- [start:watch]
watch = written.Processor(source=file_source()).watch("app.conf", notices=file_notices())
# --8<-- [end:watch]
saved = False
with watch:
    for event in watch:
        if isinstance(event, LoadedEvent):
            print(f"port {rendered.render(event.graph).block.directives('port')[0].values[0].integer()}")
        if saved:
            break  # leaving the loop closes the watch
        Path("app.conf").write_text("port 9090;\n", encoding="utf-8")  # another program saves the file
        saved = True
# --8<-- [end:main]
