# Sample "watch_each" (examples/samples.json): the callback form of the watch. The listener changes the file after the
# first event without calling check(), so the clock finds the change. The user guide includes the regions between the
# --8<-- markers; py/tests/test_examples.py runs this file and compares what it prints with
# examples/expected/watch_each.txt.
# --8<-- [start:main]
import threading

import knobly as vl
from knobly import rendered, written
from knobly.written import LoadedEvent

files = {"app.conf": "port 8080;\n"}
seen = 0
two_events = threading.Event()


# --8<-- [start:watcher]
def on_event(event: written.WatchEvent) -> None:  # runs on knobly's thread
    global seen
    if isinstance(event, LoadedEvent):
        print(f"port {rendered.render(event.graph).block.directives('port')[0].values[0].integer()}")
    seen += 1
    if seen == 1:
        files["app.conf"] = "port 9090;\n"  # no check(): the next look finds it
    if seen == 2:
        two_events.set()


watcher = written.Processor(source=vl.memory_source(files)).watch_each("app.conf", on_event, check_seconds=0.05)
two_events.wait()
watcher.close()
watcher.join()  # re-raises the listener's exception, if it raised one
# --8<-- [end:watcher]
print("ended")
# --8<-- [end:main]
