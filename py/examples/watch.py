# Sample "watch" (examples/samples.json): pull a watch's events while a program changes the files, deletes the root
# and puts it back. The user guide includes the regions between the --8<-- markers; py/tests/test_examples.py runs
# this file and compares what it prints with examples/expected/watch.txt.
# --8<-- [start:main]
from collections.abc import Callable

import knobly as vl
from knobly import rendered, written
from knobly.written import LoadedEvent, UnreadableEvent


def port(graph: written.DocumentGraph) -> int:
    return rendered.render(graph).block.directives("port")[0].values[0].integer()


files = {"app.conf": "port 8080;\n"}
watch = written.Processor(source=vl.memory_source(files)).watch("app.conf")

# What happens to the files after each event: a save, a delete, the file put back as it was.
edits: list[Callable[[], object]] = [
    lambda: files.update({"app.conf": "port 9090;\n"}),
    lambda: files.pop("app.conf"),
    lambda: files.update({"app.conf": "port 9090;\n"}),
]

# --8<-- [start:loop]
for event in watch:
    match event:
        case LoadedEvent(graph):
            print(f"loaded: port {port(graph)}, version {graph.version[:12]}")
        case UnreadableEvent(error):
            print(f"unreadable: {', '.join(error.paths)}")
        case _:
            pass  # a kind added later
    if edits:
        edits.pop(0)()
        watch.check()  # look now, without waiting for the clock
    else:
        watch.close()  # the loop ends
# --8<-- [end:loop]
print("closed")
# --8<-- [end:main]
