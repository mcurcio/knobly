// Sample "watch_files" (examples/samples.json): watch a file on disk with the file system's own notices, and save it.
// ctest examples_watch_files runs it in a copy of examples/fixtures/watch and compares what it prints with
// examples/expected/watch_files.txt.
// --8<-- [start:main]
#include <knobly/files.hpp>
#include <knobly/rendered.hpp>
#include <knobly/written.hpp>

#include <fstream>
#include <iostream>
#include <optional>

namespace vl = knobly;
namespace vw = knobly::written;
namespace vr = knobly::rendered;

int main() {
    // --8<-- [start:watch]
    const vw::processor config({.source = vl::files::file_source()});
    const vw::watch watch = config.watch("app.conf", {.notices = vl::files::file_notices()});
    // --8<-- [end:watch]
    bool saved = false;
    while (const std::optional<vw::watch_event> event = watch.next()) {
        if (const auto loaded = event->as<vw::loaded_event>()) {
            const vr::rendered tree = vr::render(loaded->graph());
            std::cout << "port " << tree.block().directives("port").at(0).values().at(0).integer() << '\n';
        }
        if (saved) {
            watch.close();
        } else {
            std::ofstream("app.conf") << "port 9090;\n";  // another program saves the file
            saved = true;
        }
    }
}
// --8<-- [end:main]
