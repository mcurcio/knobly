// Sample "watch_files" (examples/samples.json): watch a file on disk with the file system's own notices, and save it.
// ts/examples/examples.test.ts runs this file in a copy of examples/fixtures/watch and compares what it prints with
// examples/expected/watch_files.txt.
// --8<-- [start:main]
import { writeFileSync } from "node:fs";

import { knobly, WatchEventKind } from "knobly/written";
import { render } from "knobly/rendered";
import { fileNotices, fileSource } from "knobly/node";

// --8<-- [start:watch]
const watch = knobly({ source: fileSource() }).watch("app.conf", { notices: fileNotices() });
// --8<-- [end:watch]
let saved = false;
for await (const event of watch) {
  if (event.kind === WatchEventKind.Loaded) {
    console.log(`port ${render(event.graph).block.directives("port")[0]?.values[0]?.integer()}`);
  }
  if (saved) {
    watch.close();
  } else {
    writeFileSync("app.conf", "port 9090;\n"); // another program saves the file
    saved = true;
  }
}
// --8<-- [end:main]
