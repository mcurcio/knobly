// Sample "watch_each" (examples/samples.json): the callback form of the watch. The listener changes the file after the
// first event without calling check(), so the clock finds the change. ctest examples_watch_each compares what it
// prints with examples/expected/watch_each.txt.
// --8<-- [start:main]
#include <knobly/rendered.hpp>
#include <knobly/written.hpp>

#include <chrono>
#include <iostream>
#include <latch>
#include <memory>
#include <string>

namespace vl = knobly;
namespace vw = knobly::written;
namespace vr = knobly::rendered;
using namespace std::chrono_literals;

int main() {
    auto files = std::make_shared<vl::ordered_map<std::string, std::string>>();
    files->insert_or_assign("app.conf", "port 8080;\n");
    int seen = 0;
    std::latch two_events(1);

    // --8<-- [start:watcher]
    const auto on_event = [&](const vw::watch_event& event) {  // runs on knobly's thread
        if (const auto loaded = event.as<vw::loaded_event>()) {
            const vr::rendered tree = vr::render(loaded->graph());
            std::cout << "port " << tree.block().directives("port").at(0).values().at(0).integer() << '\n';
        }
        // The map is edited here, on the thread that calls the source: a memory source is not safe to edit from
        // another thread while the watcher runs.
        if (++seen == 1) files->insert_or_assign("app.conf", "port 9090;\n");  // no check(): the next look finds it
        if (seen == 2) two_events.count_down();
    };

    const vw::watcher watcher =
        vw::processor({.source = vl::memory_source(files)}).watch_each("app.conf", on_event, {.check_seconds = 50ms});
    two_events.wait();
    watcher.close();
    watcher.wait();  // rethrows the listener's exception, if it threw one
    // --8<-- [end:watcher]
    std::cout << "ended\n";
}
// --8<-- [end:main]
