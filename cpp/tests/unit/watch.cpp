// The watch (spec 6.11; ts/src/written/watch.test.ts): graph.version against the NIST vectors and the shared cases
// (conformance/watch/version.json), every row of the events table, the two-looks rule, notices, check(), close() from
// another thread, the watch's own errors and the callback form. Driven by check() and a fake notices adapter over a
// locked memory source whose calls the test can count and hold; check seconds is an hour, so no test waits on the
// clock but the one that sets it short. A step that must send nothing is shown to have gone back to waiting by a
// second look it makes in the same next().
#include <knobly/extensions.hpp>
#include <knobly/written.hpp>

#include <knobly/detail/written/answers.hpp>
#include <knobly/detail/written/core.hpp>
#include <knobly/detail/written/sha256.hpp>

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <filesystem>
#include <fstream>
#include <future>
#include <limits>
#include <memory>
#include <mutex>
#include <optional>
#include <sstream>
#include <stdexcept>
#include <string>
#include <thread>
#include <utility>
#include <vector>

#include <catch2/catch_test_macros.hpp>

#include "../../conformance/json.hpp"

namespace vl = knobly;
namespace vw = knobly::written;
namespace json = adapter::json;
using namespace std::chrono_literals;

namespace {

// --- the version
// ------------------------------------------------------------------------------------------------------

json::value fixture() {
    const std::filesystem::path path =
        std::filesystem::path(__FILE__).parent_path() / "../../../conformance/watch/version.json";
    std::ifstream in(path, std::ios::binary);
    REQUIRE(in.good());
    std::ostringstream text;
    text << in.rdbuf();
    return json::parse(text.str());
}

const json::array& items(const json::value& v) { return *std::get<std::shared_ptr<json::array>>(v.data); }
const json::object& members(const json::value& v) { return *std::get<std::shared_ptr<json::object>>(v.data); }
const std::string& str(const json::value& v) { return std::get<std::string>(v.data); }
bool is_null(const json::value* v) { return v == nullptr || std::holds_alternative<std::nullptr_t>(v->data); }

std::vector<vw::detail::answer> answers_of(const json::value& list) {
    std::vector<vw::detail::answer> out;
    for (const json::value& a : items(list)) {
        if (str(*a.find("ask")) == "resolve") {
            std::optional<std::vector<std::string>> paths;
            if (!is_null(a.find("paths"))) {
                paths.emplace();
                for (const json::value& p : items(*a.find("paths"))) {
                    paths->push_back(str(p));
                }
            }
            out.emplace_back(vw::detail::resolve_answer{str(*a.find("spec")), str(*a.find("parent path")), paths});
        } else {
            const json::value* text = a.find("text");
            out.emplace_back(vw::detail::read_answer{str(*a.find("path")),
                                                     is_null(text) ? std::nullopt : std::optional(str(*text))});
        }
    }
    return out;
}

// --- a source and notices the test drives ---------------------------------------------------------------------------

/// A memory source made safe to change from the test while the watch reads it on another thread: each call is
/// counted, and can be held until released.
class files_source final : public vl::document_source {
public:
    vl::sequence<std::string> resolve(std::string_view spec, const vl::load_context& context) const override {
        std::unique_lock<std::mutex> lock(mutex_);
        enter(lock);
        return inner_->resolve(spec, context);
    }
    std::string read(std::string_view path) const override {
        std::unique_lock<std::mutex> lock(mutex_);
        enter(lock);
        return inner_->read(path);
    }

    void set(const std::string& path, const std::string& text) {
        const std::lock_guard<std::mutex> lock(mutex_);
        files_->insert_or_assign(path, text);
    }
    void erase(const std::string& path) {
        const std::lock_guard<std::mutex> lock(mutex_);
        files_->erase(path);
    }
    std::size_t calls() const {
        const std::lock_guard<std::mutex> lock(mutex_);
        return calls_;
    }
    /// Waits until the source has been called `n` times in all.
    void wait_for(std::size_t n) const {
        std::unique_lock<std::mutex> lock(mutex_);
        changed_.wait(lock, [&] { return calls_ >= n; });
    }
    void hold() {
        const std::lock_guard<std::mutex> lock(mutex_);
        held_ = true;
    }
    void release() {
        {
            const std::lock_guard<std::mutex> lock(mutex_);
            held_ = false;
        }
        changed_.notify_all();
    }

private:
    void enter(std::unique_lock<std::mutex>& lock) const {
        ++calls_;
        changed_.notify_all();
        changed_.wait(lock, [&] { return !held_; });
    }

    std::shared_ptr<vl::ordered_map<std::string, std::string>> files_ =
        std::make_shared<vl::ordered_map<std::string, std::string>>();
    std::shared_ptr<vl::document_source> inner_ = vl::memory_source(files_);
    mutable std::mutex mutex_;
    mutable std::condition_variable changed_;
    mutable std::size_t calls_ = 0;
    bool held_ = false;
};

/// A change notices adapter the test drives: each start is recorded, with whether the one before was closed then.
class fake_notices final : public vl::change_notices {
public:
    struct started {
        vl::notice_targets targets;
        vl::notify notify;
        std::shared_ptr<std::atomic<bool>> closed;
        bool previous_closed_at_start;
    };

    std::shared_ptr<vl::notice_handle> start(const vl::notice_targets& targets, vl::notify notify) const override {
        if (failing) {
            throw std::runtime_error("no notices here");
        }
        const std::lock_guard<std::mutex> lock(mutex_);
        auto closed = std::make_shared<std::atomic<bool>>(false);
        starts_.push_back({targets, std::move(notify), closed, !starts_.empty() && starts_.back().closed->load()});
        return std::make_shared<handle>(closed);
    }

    std::vector<started> starts() const {
        const std::lock_guard<std::mutex> lock(mutex_);
        return starts_;
    }

    /// Notifies through the newest start.
    void notify(vl::notice_kind kind) const {
        vl::notify last;
        {
            const std::lock_guard<std::mutex> lock(mutex_);
            REQUIRE(!starts_.empty());
            last = starts_.back().notify;
        }
        last(kind);
    }

    bool failing = false;

private:
    struct handle final : vl::notice_handle {
        explicit handle(std::shared_ptr<std::atomic<bool>> c) : closed(std::move(c)) {}
        void close() const override { closed->store(true); }
        std::shared_ptr<std::atomic<bool>> closed;
    };
    mutable std::mutex mutex_;
    mutable std::vector<started> starts_;
};

struct watched {
    std::shared_ptr<files_source> source = std::make_shared<files_source>();
    std::shared_ptr<fake_notices> notices = std::make_shared<fake_notices>();
    std::optional<vw::watch> watch;

    explicit watched(std::initializer_list<std::pair<const char*, const char*>> files, std::string root = "main.conf",
                     std::chrono::duration<double> check = 1h) {
        for (const auto& [path, text] : files) {
            source->set(path, text);
        }
        watch = vw::processor({.source = source, .extensions = {vl::extensions::include()}})
                    .watch(root, {.check_seconds = check, .notices = notices});
    }
    ~watched() { watch->close(); }

    vw::watch_event next() const {
        std::optional<vw::watch_event> event = watch->next();
        REQUIRE(event.has_value());
        return *event;
    }
    /// The next event, pulled on another thread.
    struct step {
        vw::watch watch;
        std::future<std::optional<vw::watch_event>> result;
        std::optional<vw::watch_event> get() { return result.get(); }
        std::future_status wait_for(std::chrono::milliseconds time) const { return result.wait_for(time); }
        ~step() {
            if (result.valid()) {
                watch.close();  // a check that failed before get(): end the step, so its thread can be joined
            }
        }
    };
    step pending() const {
        return {*watch, std::async(std::launch::async, [w = *watch] { return w.next(); })};
    }
    /// A look happens (2 calls for one file: resolve and read), proving the step that made it is still waiting.
    void look_once(std::size_t calls_per_look = 2) const {
        const std::size_t before = source->calls();
        watch->check();
        source->wait_for(before + calls_per_look);
    }
};

vw::document_graph loaded(const vw::watch_event& event) {
    REQUIRE(event.kind() == vl::watch_event_kind::loaded);
    return event.as<vw::loaded_event>()->graph();
}

bool ready(const watched::step& step) { return step.wait_for(0ms) == std::future_status::ready; }

}  // namespace

// --- graph.version --------------------------------------------------------------------------------------------------

TEST_CASE("sha256 hashes the NIST vectors (FIPS 180-4)", "[version]") {
    using vw::detail::sha256_hex;
    CHECK(sha256_hex("") == "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    CHECK(sha256_hex("abc") == "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    CHECK(sha256_hex("abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq") ==
          "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
    CHECK(
        sha256_hex("abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmn"
                   "opqrstnopqrstu") == "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1");
    CHECK(sha256_hex(std::string(1000000, 'a')) == "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
}

TEST_CASE("each shared load case gives its version (conformance/watch/version.json)", "[version]") {
    const json::value cases = fixture();
    for (const json::value& c : items(*cases.find("loads"))) {
        INFO(str(*c.find("name")));
        auto files = std::make_shared<vl::ordered_map<std::string, std::string>>();
        for (const auto& [path, text] : members(*c.find("files"))) {
            files->insert_or_assign(path, str(text));
        }
        std::vector<std::shared_ptr<vw::extension>> extensions;
        for (const json::value& name : items(*c.find("extensions"))) {
            REQUIRE(str(name) == "include");
            extensions.push_back(vl::extensions::include());
        }
        const vw::document_graph graph =
            vw::processor({.source = vl::memory_source(files), .extensions = extensions}).load(str(*c.find("root")));
        CHECK(vw::detail::version_of(answers_of(*c.find("answers"))) == str(*c.find("version")));
        CHECK(graph.version() == str(*c.find("version")));
    }
}

TEST_CASE("each shared answers case gives its version (failures, sorting, a lone surrogate)", "[version]") {
    const json::value cases = fixture();
    for (const json::value& c : items(*cases.find("answers"))) {
        INFO(str(*c.find("name")));
        std::vector<vw::detail::answer> answers = answers_of(*c.find("answers"));
        for (vw::detail::answer& a : answers) {  // as a load keeps them: a resolve's paths sorted
            if (auto* r = std::get_if<vw::detail::resolve_answer>(&a); r != nullptr && r->paths) {
                std::sort(r->paths->begin(), r->paths->end());
            }
        }
        CHECK(vw::detail::version_of(answers) == str(*c.find("version")));
    }
}

TEST_CASE("the version is hashed when first asked for, then only it is kept", "[version]") {
    auto files = std::make_shared<vl::ordered_map<std::string, std::string>>();
    files->insert_or_assign("main.conf", "x 1;\n");
    const vw::processor processor({.source = vl::memory_source(files)});
    const std::string expected = processor.load("main.conf").version();
    const vw::document_graph graph = processor.load("main.conf");
    const vw::detail::graph_core* core = knobly::detail::node_of<vw::detail::graph_core>(graph);
    CHECK(core->load_answers != nullptr);  // a plain load hashes nothing: the answers wait for the first ask
    graph.root().replace_with_text(vl::text("x 2;\n"));
    static_cast<void>(graph.read());
    CHECK(graph.version() == expected);  // asked first after the edits: still the load's
    CHECK(core->load_answers == nullptr);
    CHECK(graph.version() == expected);
}

TEST_CASE("the version is fixed at load: edits, read and save leave it alone", "[version]") {
    auto files = std::make_shared<vl::ordered_map<std::string, std::string>>();
    files->insert_or_assign("main.conf", "x 1;\n");
    const vw::processor processor({.source = vl::memory_source(files)});
    const vw::document_graph graph = processor.load("main.conf");
    const std::string version = graph.version();
    CHECK(processor.load("main.conf").version() == version);
    graph.root().replace_with_text(vl::text("x 2;\n"));
    static_cast<void>(graph.read());
    static_cast<void>(graph.save(vl::memory_writer(files)));
    CHECK(files->find("main.conf") == "x 2;\n");
    CHECK(graph.version() == version);
    CHECK(processor.load("main.conf").version() != version);
}

// --- the events table (spec 6.11)
// -------------------------------------------------------------------------------------

TEST_CASE("watch starts: loaded, the first load; nothing is read before it is asked for", "[watch]") {
    const watched w({{"main.conf", "x 1;\n"}});
    CHECK(w.source->calls() == 0);
    CHECK(loaded(w.next()).root().text() == "x 1;\n");
    CHECK(w.source->calls() == 2);
}

TEST_CASE("watch starts on a root it cannot read: unreadable, whose error names the root", "[watch]") {
    const watched w({});
    const vw::watch_event event = w.next();
    REQUIRE(event.kind() == vl::watch_event_kind::unreadable);
    CHECK(event.as<vw::unreadable_event>()->error().paths() == vl::sequence<std::string>{"main.conf"});
}

TEST_CASE("a file saved with new text: loaded with a new version", "[watch]") {
    const watched w({{"main.conf", "x 1;\n"}});
    const std::string v1 = loaded(w.next()).version();
    w.source->set("main.conf", "x 2;\n");
    w.watch->check();
    const vw::document_graph graph = loaded(w.next());
    CHECK(graph.root().text() == "x 2;\n");
    CHECK(graph.version() != v1);
}

TEST_CASE("a file saved with the same text, or touched: no event", "[watch]") {
    const watched w({{"main.conf", "x 1;\n"}});
    static_cast<void>(w.next());
    auto step = w.pending();
    w.source->wait_for(4);  // the look on entering the step
    w.source->set("main.conf", "x 1;\n");
    w.look_once();
    w.look_once();
    CHECK(!ready(step));
    w.watch->close();
    CHECK(!step.get().has_value());
}

TEST_CASE("an include or a glob starts matching a new file, or stops: loaded each time", "[watch]") {
    const watched w({{"main.conf", "@include \"parts/*.conf\";\n"}});
    const std::string v1 = loaded(w.next()).version();
    w.source->set("parts/a.conf", "a;\n");
    w.watch->check();
    const vw::document_graph v2 = loaded(w.next());
    CHECK(v2.documents().size() == 2);
    CHECK(v2.documents().contains("parts/a.conf"));
    w.source->erase("parts/a.conf");
    w.watch->check();
    const vw::document_graph v3 = loaded(w.next());
    CHECK(v3.documents().size() == 1);
    CHECK(v3.version() == v1);
}

TEST_CASE("the root deleted, then put back as it was: unreadable, then loaded with the version from before",
          "[watch]") {
    const watched w({{"main.conf", "x 1;\n"}});
    const std::string v1 = loaded(w.next()).version();
    w.source->erase("main.conf");
    w.watch->check();
    CHECK(w.next().kind() == vl::watch_event_kind::unreadable);
    w.source->set("main.conf", "x 1;\n");
    w.watch->check();
    CHECK(loaded(w.next()).version() == v1);
}

TEST_CASE("the root unreadable for a long time: one unreadable, not one per look", "[watch]") {
    const watched w({});
    CHECK(w.next().kind() == vl::watch_event_kind::unreadable);
    auto step = w.pending();
    w.source->wait_for(2);  // the look on entering the step: one resolve, which found nothing
    for (int i = 0; i < 5; ++i) {
        w.look_once(1);
    }
    CHECK(!ready(step));
    w.watch->close();
    CHECK(!step.get().has_value());
}

TEST_CASE("a root that stays unreadable for a new reason: still one unreadable, then loaded when it reads", "[watch]") {
    const watched w({{"a.conf", "a;\n"}, {"b.conf", "b;\n"}}, "*.conf");
    CHECK(w.next().kind() == vl::watch_event_kind::unreadable);  // the root names two files
    auto step = w.pending();
    w.source->wait_for(2);
    w.source->set("c.conf", "c;\n");  // three now: the answers differ, the load is still unreadable
    w.look_once(2);                   // the look, then the load's resolve
    w.look_once(1);                   // a second look: the step went back to waiting
    CHECK(!ready(step));
    w.source->erase("b.conf");
    w.source->erase("c.conf");
    w.watch->check();
    CHECK(loaded(*step.get()).root().text() == "a;\n");
}

TEST_CASE("a file saved with a syntax error: loaded, the error in the graph's diagnostics", "[watch]") {
    const watched w({{"main.conf", "x 1;\n"}});
    static_cast<void>(w.next());
    w.source->set("main.conf", "x 1\n");
    w.watch->check();
    CHECK(!loaded(w.next()).diagnostics().empty());
}

TEST_CASE("the program busy while three saves land: one loaded, for the files as they are when it asks", "[watch]") {
    const watched w({{"main.conf", "x 1;\n"}});
    static_cast<void>(w.next());
    for (const char* text : {"x 2;\n", "x 3;\n", "x 4;\n"}) {
        w.source->set("main.conf", text);
        w.notices->notify(vl::notice_kind::finished);
    }
    CHECK(loaded(w.next()).root().text() == "x 4;\n");
    const std::size_t calls = w.source->calls();
    auto step = w.pending();
    w.source->wait_for(calls + 2);
    w.look_once();
    CHECK(!ready(step));
    w.watch->close();
    CHECK(!step.get().has_value());
}

// --- when the watch loads (spec 6.11) -------------------------------------------------------------------------------

TEST_CASE("a changed notice loads only when two looks in a row agree", "[watch]") {
    const watched w({{"main.conf", "x 1;\n"}});
    static_cast<void>(w.next());
    auto step = w.pending();
    w.source->wait_for(4);  // the look on entering the step, before the change
    w.source->set("main.conf", "x 2;\n");
    w.notices->notify(vl::notice_kind::changed);
    w.source->wait_for(6);  // one look saw the change; it waits for a second to agree
    CHECK(!ready(step));
    w.notices->notify(vl::notice_kind::changed);
    CHECK(loaded(*step.get()).root().text() == "x 2;\n");
}

TEST_CASE("a save caught half done is not handed over when the next look differs", "[watch]") {
    const watched w({{"main.conf", "x 1;\ny 1;\n"}});
    static_cast<void>(w.next());
    auto step = w.pending();
    w.source->wait_for(4);
    w.source->set("main.conf", "");  // emptied before it is written
    w.notices->notify(vl::notice_kind::changed);
    w.source->wait_for(6);
    w.source->set("main.conf", "x 2;\ny 2;\n");
    w.notices->notify(vl::notice_kind::changed);
    w.source->wait_for(8);
    CHECK(!ready(step));
    w.notices->notify(vl::notice_kind::changed);
    CHECK(loaded(*step.get()).root().text() == "x 2;\ny 2;\n");
}

TEST_CASE("a finished notice loads at once", "[watch]") {
    const watched w({{"main.conf", "x 1;\n"}});
    static_cast<void>(w.next());
    w.source->set("main.conf", "x 2;\n");
    w.notices->notify(vl::notice_kind::finished);
    CHECK(loaded(w.next()).root().text() == "x 2;\n");
}

TEST_CASE("check() from another thread loads at once while a step waits", "[watch]") {
    const watched w({{"main.conf", "x 1;\n"}});
    static_cast<void>(w.next());
    auto step = w.pending();
    w.source->wait_for(4);
    w.source->set("main.conf", "x 2;\n");
    w.watch->check();
    CHECK(loaded(*step.get()).root().text() == "x 2;\n");
}

TEST_CASE("the clock: every check seconds a look, and two that agree load", "[watch]") {
    const watched w({{"main.conf", "x 1;\n"}}, "main.conf", 10ms);
    static_cast<void>(w.next());
    w.source->set("main.conf", "x 2;\n");
    const std::size_t before = w.source->calls();
    CHECK(loaded(w.next()).root().text() == "x 2;\n");
    CHECK(w.source->calls() >= before + 6);  // the look on entering, a second that agreed, then the load
}

// --- notices (spec 4.4, 6.11) ---------------------------------------------------------------------------------------

TEST_CASE("notices start with what the last load asked, after each load, the new before the old is closed", "[watch]") {
    const watched w({{"main.conf", "@include \"a.conf\";\n@include \"parts/*.conf\";\n"}, {"a.conf", "a;\n"}});
    static_cast<void>(w.next());
    REQUIRE(w.notices->starts().size() == 1);
    const vl::notice_targets targets = w.notices->starts()[0].targets;
    CHECK(targets.reads() == vl::sequence<std::string>{"main.conf", "a.conf"});
    CHECK(targets.specs() ==
          vl::sequence<vl::watched_spec>{{"main.conf", ""}, {"a.conf", "main.conf"}, {"parts/*.conf", "main.conf"}});
    w.source->set("a.conf", "a 2;\n");
    w.watch->check();
    static_cast<void>(w.next());
    const auto starts = w.notices->starts();
    REQUIRE(starts.size() == 2);
    CHECK(!starts[1].previous_closed_at_start);
    CHECK(starts[0].closed->load());
    w.watch->close();
    CHECK(starts[1].closed->load());
}

TEST_CASE("a notify from closed notices is ignored", "[watch]") {
    const watched w({{"main.conf", "x 1;\n"}});
    static_cast<void>(w.next());
    w.source->set("main.conf", "x 2;\n");
    w.watch->check();
    static_cast<void>(w.next());
    w.source->set("main.conf", "x 3;\n");
    w.notices->starts()[0].notify(vl::notice_kind::finished);
    const std::size_t calls = w.source->calls();
    auto step = w.pending();
    w.source->wait_for(calls + 2);  // the look on entering sees x 3, and (the notice ignored) waits for a second
    // Had the notice counted, the step would load at once: a bounded wait can only miss that, never fail wrongly.
    CHECK(step.wait_for(200ms) != std::future_status::ready);
    w.watch->close();
    CHECK(!step.get().has_value());
}

TEST_CASE("notices that fail to start leave the watch looking", "[watch]") {
    watched w({{"main.conf", "x 1;\n"}});
    w.notices->failing = true;
    static_cast<void>(w.next());
    w.source->set("main.conf", "x 2;\n");
    w.watch->check();
    CHECK(loaded(w.next()).root().text() == "x 2;\n");
}

// --- closing (spec 6.11) --------------------------------------------------------------------------------------------

TEST_CASE("close from another thread ends a waiting step at once; later steps end too", "[watch]") {
    const watched w({{"main.conf", "x 1;\n"}});
    static_cast<void>(w.next());
    auto step = w.pending();
    w.source->wait_for(4);
    std::thread([w = *w.watch] {
        w.close();
        w.close();
    }).join();
    CHECK(!step.get().has_value());
    CHECK(!w.watch->next().has_value());
    CHECK(w.notices->starts()[0].closed->load());
}

TEST_CASE("a load in progress at close finishes and sends nothing", "[watch]") {
    const watched w({{"main.conf", "x 1;\n"}});
    static_cast<void>(w.next());
    w.source->set("main.conf", "x 2;\n");
    w.watch->check();
    w.source->hold();
    auto step = w.pending();
    w.source->wait_for(3);  // the step's first call is held
    w.watch->close();
    w.source->release();
    CHECK(!step.get().has_value());
}

TEST_CASE("destroying the last handle closes the watch and its notices", "[watch]") {
    auto source = std::make_shared<files_source>();
    source->set("main.conf", "x;\n");
    auto notices = std::make_shared<fake_notices>();
    {
        const vw::watch watch = vw::processor({.source = source}).watch("main.conf", {.notices = notices});
        static_cast<void>(watch.next());
    }
    CHECK(notices->starts()[0].closed->load());
}

// --- the watch's own errors and overrides (spec 6.11)
// -----------------------------------------------------------------

TEST_CASE("check seconds that is not a finite duration above 0 is a misuse error", "[watch]") {
    const vw::processor processor({.source = std::make_shared<files_source>()});
    for (const double seconds :
         {0.0, -1.0, std::numeric_limits<double>::quiet_NaN(), std::numeric_limits<double>::infinity()}) {
        CHECK_THROWS_AS(processor.watch("main.conf", {.check_seconds = std::chrono::duration<double>(seconds)}),
                        vl::misuse_error);
    }
    CHECK_THROWS_AS(processor.watch_each("main.conf", [](const vw::watch_event&) {}, {.check_seconds = 0s}),
                    vl::misuse_error);
}

TEST_CASE("watch raises at once what load raises for the overrides", "[watch]") {
    const vw::processor processor({.source = std::make_shared<files_source>()});
    CHECK_THROWS_AS(processor.watch("main.conf", {.overrides = {{"a-b", vl::text("1")}}}), vl::misuse_error);
    CHECK_THROWS_AS(processor.watch("main.conf", {.overrides = {{"p", vl::text("1;")}}}), vl::bad_text_error);
    CHECK_THROWS_AS(processor.watch_each("main.conf", nullptr), vl::argument_type_error);
}

TEST_CASE("each load takes the watch's own overrides; a set override on a handed graph is not carried", "[watch]") {
    auto source = std::make_shared<files_source>();
    source->set("main.conf", "x $p;\n");
    const vw::watch watch = vw::processor({.source = source})
                                .watch("main.conf", {.overrides = {{"p", vl::text("1")}}, .check_seconds = 1h});
    const vw::document_graph first = loaded(*watch.next());
    CHECK(std::string(first.overrides().find("p")->view()) == "1");
    first.set_override("p", vl::text("2"));
    source->set("main.conf", "x $p;\ny;\n");
    watch.check();
    CHECK(std::string(loaded(*watch.next()).overrides().find("p")->view()) == "1");
    watch.close();
}

// --- watch_each: the callback form (spec 6.11) ----------------------------------------------------------------------

TEST_CASE("watch_each calls the listener with each event on knobly's thread, one at a time", "[watch_each]") {
    auto source = std::make_shared<files_source>();
    source->set("main.conf", "x 1;\n");
    std::mutex mutex;
    std::condition_variable seen_wake;
    std::vector<std::string> seen;
    std::vector<std::thread::id> threads;
    const vw::watcher watcher = vw::processor({.source = source})
                                    .watch_each("main.conf",
                                                [&](const vw::watch_event& event) {
                                                    const std::lock_guard<std::mutex> lock(mutex);
                                                    seen.push_back(event.as<vw::loaded_event>()->graph().root().text());
                                                    threads.push_back(std::this_thread::get_id());
                                                    seen_wake.notify_all();
                                                },
                                                {.check_seconds = 1h});
    const auto wait_for = [&](std::size_t n) {
        std::unique_lock<std::mutex> lock(mutex);
        seen_wake.wait(lock, [&] { return seen.size() >= n; });
    };
    wait_for(1);
    source->set("main.conf", "x 2;\n");
    watcher.check();
    wait_for(2);
    watcher.close();
    watcher.wait();
    CHECK(seen == std::vector<std::string>{"x 1;\n", "x 2;\n"});
    CHECK(threads[0] == threads[1]);
    CHECK(threads[0] != std::this_thread::get_id());
}

TEST_CASE("a listener that raises ends the watcher, and wait() rethrows its exception", "[watch_each]") {
    auto source = std::make_shared<files_source>();
    source->set("main.conf", "x;\n");
    auto notices = std::make_shared<fake_notices>();
    const vw::watcher watcher =
        vw::processor({.source = source})
            .watch_each("main.conf", [](const vw::watch_event&) { throw std::domain_error("boom"); },
                        {.check_seconds = 1h, .notices = notices});
    CHECK_THROWS_AS(watcher.wait(), std::domain_error);
    CHECK_THROWS_AS(watcher.wait(), std::domain_error);  // each wait says how it ended
    CHECK(notices->starts()[0].closed->load());
}

TEST_CASE("close from inside the listener ends the watcher after the listener returns", "[watch_each]") {
    auto source = std::make_shared<files_source>();
    source->set("main.conf", "x 1;\n");
    std::atomic<int> calls = 0;
    std::atomic<bool> refused = false;
    std::optional<vw::watcher> watcher;
    std::mutex made;
    made.lock();
    watcher = vw::processor({.source = source})
                  .watch_each("main.conf",
                              [&](const vw::watch_event&) {
                                  const std::lock_guard<std::mutex> ready(made);
                                  ++calls;
                                  watcher->close();
                                  try {
                                      watcher->wait();  // it would wait for itself
                                  } catch (const vl::misuse_error&) {
                                      refused = true;
                                  }
                              },
                              {.check_seconds = 1h});
    made.unlock();
    watcher->wait();
    CHECK(calls == 1);
    CHECK(refused);
}

TEST_CASE("destroying the watcher's last handle from inside its listener does not join its own thread",
          "[watch_each]") {
    auto source = std::make_shared<files_source>();
    source->set("main.conf", "x;\n");
    std::promise<void> done;
    auto holder = std::make_shared<std::optional<vw::watcher>>();
    std::mutex made;
    made.lock();
    *holder =
        vw::processor({.source = source})
            .watch_each("main.conf",
                        [holder, &made, &done](const vw::watch_event&) {
                            {
                                const std::lock_guard<std::mutex> ready(made);
                            }
                            holder->reset();  // the last handle: its node closes and lets this thread finish alone
                            done.set_value();
                        },
                        {.check_seconds = 1h});
    made.unlock();
    done.get_future().wait();
    holder.reset();
}
