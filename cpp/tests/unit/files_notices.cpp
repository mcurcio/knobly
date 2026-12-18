// files::file_notices() (spec 4.4) against the real filesystem, in a fresh directory under the build tree: a write in
// place, a save by rename and a new file a glob matches each give a "finished" notice (a new file a "changed" one
// first, when it is created); a delete and a rename away from a name of interest give only "changed" (the middle of a
// save, never its end); a file of no interest gives none; and a watch over the file source with an hour between looks
// sees a save through the notices alone. Linux only (inotify); elsewhere the notices never fire, which the last case
// checks. A wait for a notice is bounded only so a broken build fails instead of hanging.
#include <knobly/extensions.hpp>
#include <knobly/files.hpp>
#include <knobly/written.hpp>

#include <algorithm>
#include <chrono>
#include <condition_variable>
#include <cstdio>
#include <filesystem>
#include <fstream>
#include <future>
#include <memory>
#include <mutex>
#include <optional>
#include <string>
#include <vector>

#include <catch2/catch_test_macros.hpp>

namespace vl = knobly;
namespace vw = knobly::written;
namespace fs = std::filesystem;
using namespace std::chrono_literals;

namespace {

/// A fresh directory for one test case, removed again at its end.
class scratch {
public:
    explicit scratch(const std::string& name) : root_("unit_files_notices_" + name) {
        fs::remove_all(root_);
        fs::create_directories(root_);
    }
    scratch(const scratch&) = delete;
    scratch& operator=(const scratch&) = delete;
    ~scratch() {
        std::error_code ignored;
        fs::remove_all(root_, ignored);
    }
    std::string path(const std::string& relative) const { return (root_ / relative).generic_string(); }
    void write(const std::string& relative, const std::string& text) const {
        std::ofstream(path(relative), std::ios::binary) << text;
    }

private:
    fs::path root_;
};

/// Every notice the adapter gives, kept for the test to wait on.
struct recorder {
    std::mutex mutex;
    std::condition_variable wake;
    std::vector<vl::notice_kind> kinds;

    vl::notify notify() {
        return [this](vl::notice_kind kind) {
            {
                const std::lock_guard<std::mutex> lock(mutex);
                kinds.push_back(kind);
            }
            wake.notify_all();
        };
    }
    /// Whether a "finished" notice came (within the bound), then forgets what came.
    bool came() {
        std::unique_lock<std::mutex> lock(mutex);
        const auto finished = [&] {
            return std::find(kinds.begin(), kinds.end(), vl::notice_kind::finished) != kinds.end();
        };
        const bool got = wake.wait_for(lock, 5s, finished);
        kinds.clear();
        return got;
    }
    /// The first notice that came (within the bound; empty if none).
    std::optional<vl::notice_kind> first() {
        std::unique_lock<std::mutex> lock(mutex);
        if (!wake.wait_for(lock, 5s, [&] { return !kinds.empty(); })) {
            return std::nullopt;
        }
        return kinds.front();
    }
    /// Forgets every notice, once none has come for a while: one save can give several (a create, then a close).
    void settle() {
        std::unique_lock<std::mutex> lock(mutex);
        do {
            kinds.clear();
        } while (wake.wait_for(lock, 100ms, [&] { return !kinds.empty(); }));
    }
    bool none_within(std::chrono::milliseconds time) {
        std::unique_lock<std::mutex> lock(mutex);
        return !wake.wait_for(lock, time, [&] { return !kinds.empty(); });
    }
};

}  // namespace

#ifdef __linux__

TEST_CASE("file notices: a write in place, a save by rename and a new glob match are finished", "[notices]") {
    const scratch dir("kinds");
    dir.write("main.conf", "x 1;\n");
    dir.write("other.txt", "-");
    recorder seen;
    // The glob's directory: a spec joined to its parent path, as the file source joins it.
    fs::create_directories(dir.path("parts"));
    const vl::notice_targets with_glob({dir.path("main.conf")},
                                       {{dir.path("main.conf"), ""}, {"*.conf", dir.path("parts/x")}});
    const auto handle = vl::files::file_notices()->start(with_glob, seen.notify());

    dir.write("main.conf", "x 2;\n");  // in place: IN_CLOSE_WRITE
    CHECK(seen.came());
    dir.write("main.conf.tmp", "x 3;\n");
    CHECK(std::rename(dir.path("main.conf.tmp").c_str(), dir.path("main.conf").c_str()) == 0);  // IN_MOVED_TO
    CHECK(seen.came());
    seen.settle();
    {
        std::ofstream created(dir.path("parts/a.conf"), std::ios::binary);  // IN_CREATE of a glob match: "changed"
        CHECK(seen.first() == vl::notice_kind::changed);
        created << "a;\n";
    }  // IN_CLOSE_WRITE
    CHECK(seen.came());
    seen.settle();
    dir.write("other.txt", "+");  // no interest
    CHECK(seen.none_within(200ms));

    handle->close();
    handle->close();
    dir.write("main.conf", "x 4;\n");
    CHECK(seen.none_within(200ms));  // closed: no more notices
}

TEST_CASE("file notices: a delete and a rename away from a name of interest are only changed", "[notices]") {
    const scratch dir("away");
    dir.write("main.conf", "x 1;\n");
    dir.write("other.conf", "o;\n");
    const vl::notice_targets targets({dir.path("main.conf"), dir.path("other.conf")}, {});
    {
        recorder seen;
        const auto handle = vl::files::file_notices()->start(targets, seen.notify());
        // The first half of a save that moves the old file aside (vim's backup): IN_MOVED_FROM.
        REQUIRE(std::rename(dir.path("main.conf").c_str(), dir.path("main.conf~").c_str()) == 0);
        CHECK(seen.first() == vl::notice_kind::changed);
        handle->close();
    }
    {
        recorder seen;
        const auto handle = vl::files::file_notices()->start(targets, seen.notify());
        REQUIRE(std::remove(dir.path("other.conf").c_str()) == 0);  // IN_DELETE
        CHECK(seen.first() == vl::notice_kind::changed);
        handle->close();
    }
}

TEST_CASE("file notices drive a watch: a save shows without waiting for the next look", "[notices]") {
    const scratch dir("watch");
    dir.write("main.conf", "x 1;\n");
    const vw::watch watch =
        vw::processor({.source = vl::files::file_source()})
            .watch(dir.path("main.conf"), {.check_seconds = 1h, .notices = vl::files::file_notices()});
    REQUIRE(watch.next()->as<vw::loaded_event>()->graph().root().text() == "x 1;\n");
    dir.write("main.conf.tmp", "x 2;\n");
    REQUIRE(std::rename(dir.path("main.conf.tmp").c_str(), dir.path("main.conf").c_str()) == 0);
    // An hour between looks: only a notice wakes the step. Bounded, so a missing notice fails instead of hanging.
    std::future<std::optional<vw::watch_event>> step = std::async(std::launch::async, [watch] { return watch.next(); });
    const bool woke = step.wait_for(10s) == std::future_status::ready;
    watch.close();
    REQUIRE(woke);
    const std::optional<vw::watch_event> event = step.get();
    REQUIRE(event.has_value());
    CHECK(event->as<vw::loaded_event>()->graph().root().text() == "x 2;\n");
    watch.close();
}

TEST_CASE("file notices of a directory that does not exist give none, and close cleanly", "[notices]") {
    recorder seen;
    const auto handle = vl::files::file_notices()->start(vl::notice_targets({"no/such/dir/a.conf"}, {}), seen.notify());
    CHECK(seen.none_within(50ms));
    handle->close();
}

#else

TEST_CASE("file notices never fire where the platform has none", "[notices]") {
    const scratch dir("quiet");
    dir.write("main.conf", "x 1;\n");
    recorder seen;
    const auto handle = vl::files::file_notices()->start(
        vl::notice_targets({dir.path("main.conf")}, {{dir.path("main.conf"), ""}}), seen.notify());
    dir.write("main.conf", "x 2;\n");
    CHECK(seen.none_within(200ms));
    handle->close();
}

#endif
