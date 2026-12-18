// Sample "watch_each" (examples/samples.json): the callback form of the watch. The listener changes the file after
// the first event without calling check(), so the clock finds the change. ts/examples/examples.test.ts runs this file
// and compares what it prints with examples/expected/watch_each.txt.
// --8<-- [start:main]
import { memorySource } from "knobly";
import { knobly, WatchEventKind, type WatchEvent } from "knobly/written";
import { render } from "knobly/rendered";

const files: Record<string, string> = { "app.conf": "port 8080;\n" };
let seen = 0;
let sawTwo = (): void => {};
const twoEvents = new Promise<void>((resolve) => (sawTwo = resolve));

// --8<-- [start:watcher]
const onEvent = (event: WatchEvent): void => {
  if (event.kind === WatchEventKind.Loaded) {
    console.log(`port ${render(event.graph).block.directives("port")[0]?.values[0]?.integer()}`);
  }
  seen += 1;
  if (seen === 1) files["app.conf"] = "port 9090;\n"; // no check(): the next look finds it
  if (seen === 2) sawTwo();
};

const watcher = knobly({ source: memorySource(files) }).watchEach("app.conf", onEvent, { checkSeconds: 0.05 });
await twoEvents;
watcher.close();
await watcher.done; // rejects with the listener's error, if it threw one
// --8<-- [end:watcher]
console.log("ended");
// --8<-- [end:main]
