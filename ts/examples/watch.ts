// Sample "watch" (examples/samples.json): pull a watch's events while a program changes the files, deletes the root
// and puts it back. ts/examples/examples.test.ts runs this file and compares what it prints with
// examples/expected/watch.txt.
// --8<-- [start:main]
import { memorySource } from "knobly";
import { knobly, WatchEventKind, type DocumentGraph } from "knobly/written";
import { render } from "knobly/rendered";

const port = (graph: DocumentGraph): number | undefined =>
  render(graph).block.directives("port")[0]?.values[0]?.integer();

const files: Record<string, string> = { "app.conf": "port 8080;\n" };
const watch = knobly({ source: memorySource(files) }).watch("app.conf");

// What happens to the files after each event: a save, a delete, the file put back as it was.
const edits = [
  () => (files["app.conf"] = "port 9090;\n"),
  () => delete files["app.conf"],
  () => (files["app.conf"] = "port 9090;\n"),
];

// --8<-- [start:loop]
for await (const event of watch) {
  switch (event.kind) {
    case WatchEventKind.Loaded:
      console.log(`loaded: port ${port(event.graph)}, version ${event.graph.version.slice(0, 12)}`);
      break;
    case WatchEventKind.Unreadable:
      console.log(`unreadable: ${event.error.paths.join(", ")}`);
      break;
    default:
      break; // a kind added later
  }
  const edit = edits.shift();
  if (edit === undefined) {
    watch.close(); // the loop ends
  } else {
    edit();
    watch.check(); // look now, without waiting for the clock
  }
}
// --8<-- [end:loop]
console.log("closed");
// --8<-- [end:main]
