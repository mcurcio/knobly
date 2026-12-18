// Sample "watch" (examples/samples.json): pull a watch's events while a program changes the files, deletes the root
// and puts it back. ctest examples_watch compares what it prints with examples/expected/watch.txt.
// --8<-- [start:main]
#include <knobly/rendered.hpp>
#include <knobly/written.hpp>

#include <cstdint>
#include <functional>
#include <iostream>
#include <memory>
#include <optional>
#include <string>
#include <vector>

namespace vl = knobly;
namespace vw = knobly::written;
namespace vr = knobly::rendered;

std::int64_t port(const vw::document_graph& graph) {
    return vr::render(graph).block().directives("port").at(0).values().at(0).integer();
}

int main() {
    auto files = std::make_shared<vl::ordered_map<std::string, std::string>>();
    files->insert_or_assign("app.conf", "port 8080;\n");
    const vw::watch watch = vw::processor({.source = vl::memory_source(files)}).watch("app.conf", {});

    // What happens to the files after each event: a save, a delete, the file put back as it was.
    std::vector<std::function<void()>> edits = {
        [&] { files->insert_or_assign("app.conf", "port 9090;\n"); },
        [&] { files->erase("app.conf"); },
        [&] { files->insert_or_assign("app.conf", "port 9090;\n"); },
    };

    // --8<-- [start:loop]
    while (const std::optional<vw::watch_event> event = watch.next()) {
        if (const auto loaded = event->as<vw::loaded_event>()) {
            const vw::document_graph graph = loaded->graph();
            std::cout << "loaded: port " << port(graph) << ", version " << graph.version().substr(0, 12) << '\n';
        } else if (const auto unreadable = event->as<vw::unreadable_event>()) {
            std::cout << "unreadable: " << unreadable->error().paths().at(0) << '\n';
        }  // else: a kind added later
        if (edits.empty()) {
            watch.close();  // the next next() is empty
        } else {
            edits.front()();
            edits.erase(edits.begin());
            watch.check();  // look now, without waiting for the clock
        }
    }
    // --8<-- [end:loop]
    std::cout << "closed\n";
}
// --8<-- [end:main]
