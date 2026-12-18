// The watch (spec 6.11; ts/src/written/watch.ts): a loop, pulled by the program's next(), that hands over a new load
// each time the files change. It looks again through the document source (the questions the last load asked,
// answers.hpp), loads again only when an answer differs (at once after check() or a finished notice, else once two
// looks in a row agree, so a save caught half done is not handed over), and sends an event only when the state
// differs from the last event sent. Nothing queues: each event holds the files as they are when it is asked for. The
// watcher runs the same loop on one thread of knobly's and calls the program's listener.
//
// Threads: check() and close() may come from any thread, as may a notify; they meet the loop through one
// watch_signal (a mutex and a condition variable). The loop's own state is touched only inside next(), which one
// mutex serializes. Package-internal: programs see the generated watch, watcher and watch_event classes.
#ifndef KNOBLY_DETAIL_WRITTEN_WATCH_HPP
#define KNOBLY_DETAIL_WRITTEN_WATCH_HPP

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cmath>
#include <condition_variable>
#include <exception>
#include <memory>
#include <mutex>
#include <optional>
#include <string>
#include <string_view>
#include <thread>
#include <utility>
#include <vector>

#include <knobly/detail/raise.hpp>
#include <knobly/detail/written/answers.hpp>
#include <knobly/detail/written/core.hpp>
#include <knobly/detail/written/processor.hpp>
#include <knobly/written.hpp>

KNOBLY_NAMESPACE_BEGIN

namespace written {

namespace detail {

/// Why the watch looks, weakest first, so the strongest reason that came while the watch was busy is kept: the clock
/// and a changed notice wait for two looks to agree; check() and a finished notice load a changed answer at once.
enum class look_reason : int { none = -1, timer = 0, changed = 1, urgent = 2 };

/// Where check(), close() and every notify meet the loop: the pending reason to look and whether the watch is closed.
/// Shared with the notify functions, which may outlive the watch.
struct watch_signal {
    std::mutex mutex;
    std::condition_variable wake;
    bool closed = false;
    look_reason reason = look_reason::none;

    void poke(look_reason r) {
        {
            const std::lock_guard<std::mutex> lock(mutex);
            if (closed) {
                return;
            }
            reason = std::max(reason, r);
        }
        wake.notify_all();
    }

    void close() {
        {
            const std::lock_guard<std::mutex> lock(mutex);
            closed = true;
        }
        wake.notify_all();
    }

    bool is_closed() {
        const std::lock_guard<std::mutex> lock(mutex);
        return closed;
    }

    /// The reason that came while the watch was busy, or the clock's.
    look_reason take() {
        const std::lock_guard<std::mutex> lock(mutex);
        return take_locked();
    }

    /// Waits for a check, a notice, close, or `check` to pass; returns why (the clock's when nothing else came).
    look_reason wait(std::chrono::duration<double> check) {
        std::unique_lock<std::mutex> lock(mutex);
        wake.wait_for(lock, check, [&] { return reason != look_reason::none || closed; });
        return take_locked();
    }

private:
    look_reason take_locked() {
        const look_reason r = reason == look_reason::none ? look_reason::timer : reason;
        reason = look_reason::none;
        return r;
    }
};

/// A watch event's node: counted itself, holding the graph or the read error.
struct watch_event_node : node {
    ::knobly::watch_event_kind kind = ::knobly::watch_event_kind::loaded;
    std::optional<::knobly::written::document_graph> graph;
    std::optional<::knobly::read_error> error;
};

/// The longest wait between looks the clock is asked for (about 11 days): a longer check seconds only looks this
/// often, and no steady_clock time point overflows.
inline constexpr std::chrono::duration<double> longest_wait{1e6};

/// The watch's state, shared by its handle's node and (for a watcher) knobly's thread.
class watch_core {
public:
    watch_core(::knobly::written::processor processor, std::string root,
               ::knobly::ordered_map<std::string, ::knobly::config_text> overrides, std::chrono::duration<double> check,
               std::shared_ptr<::knobly::change_notices> notices)
        : processor_(std::move(processor)),
          root_(std::move(root)),
          overrides_(std::move(overrides)),
          check_(std::min(check, longest_wait)),
          notices_(std::move(notices)) {}

    watch_core(const watch_core&) = delete;
    watch_core& operator=(const watch_core&) = delete;
    ~watch_core() { close(); }

    /// One step of the pull (spec 6.11): the first load, then the next event; empty once the watch is closed.
    std::optional<::knobly::written::watch_event> next() {
        const std::lock_guard<std::mutex> step(step_);
        if (signal_->is_closed()) {
            return std::nullopt;
        }
        if (!started_) {
            started_ = true;
            load_result first = load();
            if (signal_->is_closed()) {
                return std::nullopt;
            }
            return send(std::move(first));
        }
        look_reason reason = signal_->take();
        const ::knobly::document_source& source = *processor_node_of()->source;
        for (;;) {
            if (signal_->is_closed()) {
                return std::nullopt;
            }
            std::vector<answer> look = look_again(source, *last_);
            if (signal_->is_closed()) {
                return std::nullopt;
            }
            if (look == *last_) {
                previous_.reset();
            } else if (reason == look_reason::urgent || (previous_ && look == *previous_)) {
                previous_.reset();
                load_result result = load();
                if (signal_->is_closed()) {
                    return std::nullopt;
                }
                if (differs(result)) {
                    return send(std::move(result));
                }
                last_ = std::move(result.answers);
                start_notices();
            } else {
                previous_ = std::move(look);
            }
            reason = signal_->wait(check_);
        }
    }

    void check() { signal_->poke(look_reason::urgent); }

    /// Ends the watch: a waiting step returns at once, and the notices stop.
    void close() {
        signal_->close();
        std::shared_ptr<::knobly::notice_handle> handle;
        std::shared_ptr<std::atomic<bool>> active;
        {
            const std::lock_guard<std::mutex> lock(notices_mutex_);
            handle = std::move(current_);
            active = std::move(active_);
        }
        stop(handle, active);
    }

private:
    const processor_node* processor_node_of() const { return node_of<processor_node>(processor_); }

    load_result load() { return load_recorded(processor_node_of(), root_, overrides_); }

    /// Whether a load's state differs from the last event sent: loaded after loaded only when the answers differ
    /// (compared exactly, never by version); unreadable never twice in a row; loaded after unreadable always.
    bool differs(const load_result& result) const {
        if (sent_loaded_ && result.graph) {
            return *result.answers != *sent_answers_;
        }
        return sent_loaded_ || result.graph.has_value();
    }

    /// Takes a load as the last one and the last event sent, restarts the notices, and returns its event.
    ::knobly::written::watch_event send(load_result result) {
        last_ = result.answers;
        sent_answers_ = std::move(result.answers);
        sent_loaded_ = result.graph.has_value();
        start_notices();
        auto* made = new watch_event_node();
        ::knobly::written::watch_event event = make_handle<::knobly::written::watch_event>(made);
        if (result.graph) {
            made->graph = std::move(result.graph);
        } else {
            made->kind = ::knobly::watch_event_kind::unreadable;
            made->error = std::move(result.error);
        }
        return event;
    }

    /// Starts the notices for what the last load asked, then closes the old ones (spec 4.4); a failure only leaves
    /// the clock.
    void start_notices() {
        if (!notices_ || signal_->is_closed()) {
            return;
        }
        std::vector<std::string> reads;
        std::vector<::knobly::watched_spec> specs;
        for (const answer& a : *last_) {
            if (const auto* r = std::get_if<resolve_answer>(&a)) {
                specs.emplace_back(r->spec, r->parent_path);
            } else {
                reads.push_back(std::get<read_answer>(a).path);
            }
        }
        const ::knobly::notice_targets targets{::knobly::sequence<std::string>(reads),
                                               ::knobly::sequence<::knobly::watched_spec>(specs)};
        auto active = std::make_shared<std::atomic<bool>>(true);
        const ::knobly::notify notify = [signal = signal_, active](::knobly::notice_kind kind) {
            if (active->load()) {
                signal->poke(kind == ::knobly::notice_kind::finished ? look_reason::urgent : look_reason::changed);
            }
        };
        std::shared_ptr<::knobly::notice_handle> handle;
        // Notices only make a look come sooner: the clock is the guarantee (spec 4.4), so a failure is not reported.
        static_cast<void>(::knobly::detail::catch_exception([&] { handle = notices_->start(targets, notify); }));
        std::shared_ptr<::knobly::notice_handle> old;
        std::shared_ptr<std::atomic<bool>> old_active;
        {
            const std::lock_guard<std::mutex> lock(notices_mutex_);
            if (signal_->is_closed()) {  // closed meanwhile: these are not kept
                old = std::move(handle);
                old_active = std::move(active);
            } else {
                old = std::exchange(current_, std::move(handle));
                old_active = std::exchange(active_, std::move(active));
            }
        }
        stop(old, old_active);
    }

    static void stop(const std::shared_ptr<::knobly::notice_handle>& handle,
                     const std::shared_ptr<std::atomic<bool>>& active) {
        if (active) {
            active->store(false);
        }
        if (handle) {
            // The old notices are no longer listened to; nothing is left to report.
            static_cast<void>(::knobly::detail::catch_exception([&] { handle->close(); }));
        }
    }

    // Fixed when made.
    const ::knobly::written::processor processor_;
    const std::string root_;
    const ::knobly::ordered_map<std::string, ::knobly::config_text> overrides_;
    const std::chrono::duration<double> check_;
    const std::shared_ptr<::knobly::change_notices> notices_;
    const std::shared_ptr<watch_signal> signal_ = std::make_shared<watch_signal>();

    // The loop's state, touched only inside next() (under step_).
    std::mutex step_;
    bool started_ = false;
    bool sent_loaded_ = false;
    // Shared with the loads' graphs, never copied.
    std::shared_ptr<const std::vector<answer>> sent_answers_;  // the last event's (a loaded one's)
    std::shared_ptr<const std::vector<answer>> last_;          // the last load's: what a look asks again
    std::optional<std::vector<answer>> previous_;

    // The notices running now, with the flag their notify reads.
    std::mutex notices_mutex_;
    std::shared_ptr<::knobly::notice_handle> current_;
    std::shared_ptr<std::atomic<bool>> active_;
};

/// A watch handle's node: the last view's end closes the watch.
struct watch_node : node {
    explicit watch_node(std::shared_ptr<watch_core> c) : core(std::move(c)) {}
    ~watch_node() override { core->close(); }
    std::shared_ptr<watch_core> core;
};

/// What a watcher's thread shares with its handle: the watch, the listener, its thread's id, and how it ended.
struct watcher_state {
    std::shared_ptr<watch_core> watch;
    ::knobly::written::watch_listener listener;
    std::mutex mutex;
    std::condition_variable ended_wake;
    std::thread::id thread_id;  // under `mutex`: set by the thread itself before the listener can run
    bool ended = false;
    std::exception_ptr error;

    /// Whether the caller is the watcher's own thread (inside the listener). Reads only the id, under the mutex, never
    /// the std::thread object the starting thread assigns after the thread has begun.
    bool on_own_thread() {
        const std::lock_guard<std::mutex> lock(mutex);
        return thread_id == std::this_thread::get_id();
    }
};

/// A watcher handle's node: the last view's end closes the watcher and joins its thread, or, when that end comes on
/// the thread itself (inside the listener), lets the thread finish alone.
struct watcher_node : node {
    explicit watcher_node(std::shared_ptr<watcher_state> s) : state(std::move(s)) {}
    ~watcher_node() override {
        state->watch->close();
        // The std::thread itself is read here only: its assignment in watch_each happens before the last view ends.
        if (thread.joinable()) {
            if (state->on_own_thread()) {
                thread.detach();
            } else {
                thread.join();
            }
        }
    }
    std::shared_ptr<watcher_state> state;
    std::thread thread;
};

/// The pull loop, run for the program on knobly's thread: the listener with each event until the watch ends or the
/// listener raises (which ends it, its exception kept for wait()).
inline void run_watcher(const std::shared_ptr<watcher_state>& state) {
    {
        const std::lock_guard<std::mutex> lock(state->mutex);
        state->thread_id = std::this_thread::get_id();
    }
    const std::exception_ptr error = ::knobly::detail::catch_anything([&] {
        while (std::optional<::knobly::written::watch_event> event = state->watch->next()) {
            state->listener(*event);
        }
    });
    state->watch->close();
    ::knobly::written::watch_listener listener = std::move(state->listener);
    state->listener = nullptr;
    {
        const std::lock_guard<std::mutex> lock(state->mutex);
        state->error = error;
        state->ended = true;
    }
    state->ended_wake.notify_all();
    // Dropping the listener here may drop the last view of the watcher (a listener that held one): its node then
    // lets this thread finish alone.
    listener = nullptr;
}

/// The watch's own checks, raised at once (spec 6.2): the overrides as load checks them, then check seconds.
inline std::shared_ptr<watch_core> make_watch(const ::knobly::written::processor& processor, std::string_view root,
                                              ::knobly::written::watch_options options) {
    static_cast<void>(new_graph(node_of<processor_node>(processor), options.overrides));
    const std::chrono::duration<double> check = options.check_seconds.value_or(std::chrono::duration<double>(0.5));
    if (!std::isfinite(check.count()) || !(check.count() > 0)) {
        ::knobly::detail::raise(::knobly::misuse_error(
            "watch: check_seconds must be a finite number of seconds above 0, not " + std::to_string(check.count())));
    }
    return std::make_shared<watch_core>(processor, std::string(root), std::move(options.overrides), check,
                                        std::move(options.notices));
}

}  // namespace detail

KNOBLY_API ::knobly::written::watch processor::watch(std::string_view root) const { return watch(root, {}); }

/// Nothing is read until the first next(). @throws knobly::misuse_error for a bad override name, or check seconds
/// that is not a finite duration above 0; knobly::bad_text_error for an override's text the check refuses
KNOBLY_API ::knobly::written::watch processor::watch(std::string_view root,
                                                     ::knobly::written::watch_options options) const {
    return detail::make_handle<::knobly::written::watch>(
        new detail::watch_node(detail::make_watch(*this, root, std::move(options))));
}

KNOBLY_API ::knobly::written::watcher processor::watch_each(std::string_view root,
                                                            ::knobly::written::watch_listener on_event) const {
    return watch_each(root, std::move(on_event), {});
}

/// Starts knobly's thread at once. @throws knobly::argument_type_error given no listener; otherwise as watch
KNOBLY_API ::knobly::written::watcher processor::watch_each(std::string_view root,
                                                            ::knobly::written::watch_listener on_event,
                                                            ::knobly::written::watch_options options) const {
    if (!on_event) {
        ::knobly::detail::raise(
            ::knobly::argument_type_error(::knobly::detail::argument_type_message("watch_each", "on_event", "null")));
    }
    auto state = std::make_shared<detail::watcher_state>();
    state->watch = detail::make_watch(*this, root, std::move(options));
    state->listener = std::move(on_event);
    auto* made = new detail::watcher_node(state);
    ::knobly::written::watcher watcher = detail::make_handle<::knobly::written::watcher>(made);
    made->thread = std::thread([state] { detail::run_watcher(state); });
    return watcher;
}

/// Blocks until the next event; empty once the watch is closed. Precondition: the handle this is called on is not
/// destroyed while the call runs (close it from another thread instead).
KNOBLY_API std::optional<::knobly::written::watch_event> watch::next() const {
    const std::shared_ptr<detail::watch_core> core = detail::node_of<detail::watch_node>(*this)->core;
    return core->next();
}

KNOBLY_API void watch::check() const { detail::node_of<detail::watch_node>(*this)->core->check(); }

KNOBLY_API void watch::close() const { detail::node_of<detail::watch_node>(*this)->core->close(); }

KNOBLY_API void watcher::check() const { detail::node_of<detail::watcher_node>(*this)->state->watch->check(); }

KNOBLY_API void watcher::close() const { detail::node_of<detail::watcher_node>(*this)->state->watch->close(); }

/// @throws knobly::misuse_error when called from inside its own listener (it would wait for itself); else what the
/// listener raised, if it raised
KNOBLY_API void watcher::wait() const {
    detail::watcher_node* made = detail::node_of<detail::watcher_node>(*this);
    if (made->state->on_own_thread()) {
        ::knobly::detail::raise(
            ::knobly::misuse_error("watcher wait() called from inside its own listener would wait for itself"));
    }
    detail::watcher_state& state = *made->state;
    std::unique_lock<std::mutex> lock(state.mutex);
    state.ended_wake.wait(lock, [&] { return state.ended; });
    if (state.error) {
        const std::exception_ptr error = state.error;
        lock.unlock();
        ::knobly::detail::rethrow(error);
    }
}

KNOBLY_API ::knobly::watch_event_kind watch_event::kind() const noexcept {
    return detail::node_of<detail::watch_event_node>(*this)->kind;
}

KNOBLY_API ::knobly::written::document_graph loaded_event::graph() const {
    return *detail::node_of<detail::watch_event_node>(*this)->graph;
}

KNOBLY_API ::knobly::read_error unreadable_event::error() const {
    return *detail::node_of<detail::watch_event_node>(*this)->error;
}

}  // namespace written

KNOBLY_NAMESPACE_END

#endif  // KNOBLY_DETAIL_WRITTEN_WATCH_HPP
