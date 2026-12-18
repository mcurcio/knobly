// file_notices (spec 4.3, 4.4): change notices from the local filesystem's own notices. On Linux, inotify written by
// hand (a system header, no library; owner, 2026-12-18, Q1 "A"): each start opens one inotify descriptor, watches
// the directory of every target (not recursive), and runs one reader thread that waits in poll() on it and on an
// eventfd that close() writes to stop it. IN_CLOSE_WRITE and IN_MOVED_TO of a name of interest (a write closed, a
// rename into place: the end of a save) are "finished"; IN_CREATE, IN_DELETE and IN_MOVED_FROM of one (the middle of a
// save: a file created still empty, removed, moved aside) and IN_Q_OVERFLOW (events lost) are "changed", which the
// watch loads only once two looks agree. IN_MODIFY is not asked for: the close after it says more. Elsewhere the
// notices never fire, and the watch looks every check seconds. A failure (no inotify, a directory that cannot be
// watched) gives fewer notices, never an error (spec 4.4). Package-internal.
#ifndef KNOBLY_DETAIL_FILES_NOTICES_HPP
#define KNOBLY_DETAIL_FILES_NOTICES_HPP

#include <cstddef>
#include <map>
#include <memory>
#include <mutex>
#include <set>
#include <string>
#include <string_view>
#include <thread>
#include <utility>
#include <vector>

#include <knobly/detail/io/paths.hpp>
#include <knobly/detail/raise.hpp>
#include <knobly/knobly.hpp>

#ifdef __linux__
#include <poll.h>
#include <sys/eventfd.h>
#include <sys/inotify.h>
#include <unistd.h>

#include <cerrno>
#include <cstdint>
#include <cstring>
#endif

KNOBLY_NAMESPACE_BEGIN
namespace detail::files {

/// The names of interest in one directory: exact file names, and glob patterns (a spec's last segment).
struct notice_interest {
    std::set<std::string> names;
    std::vector<std::string> patterns;

    bool wants(std::string_view name) const {
        if (names.count(std::string(name)) != 0) {
            return true;
        }
        for (const std::string& pattern : patterns) {
            if (::knobly::detail::io::glob_match(pattern, name)) {
                return true;
            }
        }
        return false;
    }
};

/// Per directory (as the file source writes it: everything up to the last '/', empty for the current one), the names
/// the targets ask about: every path read, and every spec joined to its parent path as the file source joins it.
inline std::map<std::string, notice_interest> interest_of(const ::knobly::notice_targets& targets) {
    std::map<std::string, notice_interest> out;
    const auto split = [](std::string_view path) {
        const std::string_view directory = ::knobly::detail::io::directory_of(path);
        return std::pair<std::string, std::string>(directory, path.substr(directory.size()));
    };
    for (const std::string& path : targets.reads()) {
        auto [directory, name] = split(path);
        out[directory].names.insert(std::move(name));
    }
    for (const ::knobly::watched_spec& spec : targets.specs()) {
        const std::string path = ::knobly::detail::io::join(spec.parent_path(), spec.spec());
        auto [directory, name] = split(path);
        if (::knobly::detail::io::has_glob(name)) {
            out[directory].patterns.push_back(std::move(name));
        } else {
            out[directory].names.insert(std::move(name));
        }
    }
    return out;
}

/// The handle of notices that never fire: where the platform has none, or none could be started.
class quiet_notice_handle final : public ::knobly::notice_handle {
public:
    void close() const override {}
};

#ifdef __linux__

/// One start's inotify descriptor and the eventfd that stops its reader, closed when the last of the handle and the
/// reader thread lets go of them.
struct inotify_descriptors {
    int inotify;
    int stop;
    inotify_descriptors(int i, int s) noexcept : inotify(i), stop(s) {}
    inotify_descriptors(const inotify_descriptors&) = delete;
    inotify_descriptors& operator=(const inotify_descriptors&) = delete;
    ~inotify_descriptors() {
        ::close(inotify);
        ::close(stop);
    }
};

/// One start's descriptors and its reader thread. close() stops the thread and joins it (it only detaches when called
/// on that thread itself); the destructor closes. Safe from any thread, more than once.
class inotify_handle final : public ::knobly::notice_handle {
public:
    /// The events that end a save: a write closed, a rename into place. The rest of `mask` only changes a file.
    static constexpr std::uint32_t finished_mask = IN_CLOSE_WRITE | IN_MOVED_TO;
    static constexpr std::uint32_t mask = finished_mask | IN_MOVED_FROM | IN_CREATE | IN_DELETE | IN_ONLYDIR;

    inotify_handle(std::shared_ptr<inotify_descriptors> fds, std::map<int, notice_interest> watches,
                   ::knobly::notify notify)
        : fds_(fds) {
        reader_ = std::thread([fds = std::move(fds), watches = std::move(watches), notify = std::move(notify)] {
            read_events(fds->inotify, fds->stop, watches, notify);
        });
    }
    inotify_handle(const inotify_handle&) = delete;
    inotify_handle& operator=(const inotify_handle&) = delete;
    ~inotify_handle() override { close(); }

    void close() const override {
        const std::lock_guard<std::mutex> lock(mutex_);
        if (!reader_.joinable()) {
            return;
        }
        const std::uint64_t one = 1;
        static_cast<void>(::write(fds_->stop, &one, sizeof one));
        if (reader_.get_id() == std::this_thread::get_id()) {
            reader_.detach();  // it ends after this notify returns, and closes the descriptors it shares
        } else {
            reader_.join();
        }
    }

private:
    /// Waits for events until the stop descriptor is written; notifies once per batch that names a file of interest
    /// (or lost events), with the strongest kind in it: "finished" over "changed". The descriptors are the handle's,
    /// closed after this returns.
    static void read_events(int inotify, int stop, const std::map<int, notice_interest>& watches,
                            const ::knobly::notify& notify) {
        alignas(struct inotify_event) char buffer[16384];
        for (;;) {
            pollfd waiting[2] = {{inotify, POLLIN, 0}, {stop, POLLIN, 0}};
            if (::poll(waiting, 2, -1) < 0) {
                if (errno == EINTR) {
                    continue;
                }
                return;
            }
            if (waiting[1].revents != 0) {
                return;
            }
            if ((waiting[0].revents & POLLIN) == 0) {
                if (waiting[0].revents != 0) {
                    return;  // the descriptor failed: no more notices
                }
                continue;
            }
            const ssize_t got = ::read(inotify, buffer, sizeof buffer);
            if (got <= 0) {
                if (got < 0 && (errno == EINTR || errno == EAGAIN)) {
                    continue;
                }
                return;
            }
            bool finished = false;
            bool changed = false;
            for (std::size_t at = 0; at + sizeof(struct inotify_event) <= static_cast<std::size_t>(got);) {
                struct inotify_event event;
                std::memcpy(&event, buffer + at, sizeof event);
                const char* name = buffer + at + sizeof event;
                at += sizeof event + event.len;
                if ((event.mask & IN_Q_OVERFLOW) != 0) {
                    changed = true;  // events were lost: anything may have changed
                    continue;
                }
                const auto found = watches.find(event.wd);
                if (event.len == 0 || found == watches.end() ||
                    !found->second.wants(std::string_view(name, ::strnlen(name, event.len)))) {
                    continue;
                }
                if ((event.mask & finished_mask) != 0) {
                    finished = true;
                } else {
                    changed = true;
                }
            }
            if (finished || changed) {
                const ::knobly::notice_kind kind =
                    finished ? ::knobly::notice_kind::finished : ::knobly::notice_kind::changed;
                // The watch's notify does not raise; if a program's did, its notices would simply stop here.
                if (::knobly::detail::catch_exception([&] { notify(kind); })) {
                    return;
                }
            }
        }
    }

    std::shared_ptr<inotify_descriptors> fds_;
    mutable std::mutex mutex_;
    mutable std::thread reader_;
};

#endif

class file_notices final : public ::knobly::change_notices {
public:
    std::shared_ptr<::knobly::notice_handle> start(const ::knobly::notice_targets& targets,
                                                   ::knobly::notify notify) const override {
#ifdef __linux__
        const int inotify = ::inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
        if (inotify < 0) {
            return std::make_shared<quiet_notice_handle>();
        }
        std::map<int, notice_interest> watches;
        for (auto& [directory, interest] : interest_of(targets)) {
            const int wd =
                ::inotify_add_watch(inotify, directory.empty() ? "." : directory.c_str(), inotify_handle::mask);
            if (wd < 0) {
                continue;  // a missing directory: the watch's clock covers it
            }
            notice_interest& kept = watches[wd];  // two spellings of one directory share one watch
            kept.names.insert(interest.names.begin(), interest.names.end());
            kept.patterns.insert(kept.patterns.end(), interest.patterns.begin(), interest.patterns.end());
        }
        const int stop = watches.empty() ? -1 : ::eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK);
        if (stop < 0) {
            ::close(inotify);
            return std::make_shared<quiet_notice_handle>();
        }
        return std::make_shared<inotify_handle>(std::make_shared<inotify_descriptors>(inotify, stop),
                                                std::move(watches), std::move(notify));
#else
        static_cast<void>(targets);
        static_cast<void>(notify);
        return std::make_shared<quiet_notice_handle>();
#endif
    }
};

}  // namespace detail::files
KNOBLY_NAMESPACE_END

#endif  // KNOBLY_DETAIL_FILES_NOTICES_HPP
