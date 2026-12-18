// The answers a load got from its document source (spec 6.11; ts/src/written/answers.ts): every resolve and read it
// made, in the order it asked, each with what the source answered. They are the graph's version (a SHA-256 of their
// encoding) and what a watch's look asks again: the look re-asks each question and compares the answers, so a change
// shows through any source. Package-internal.
#ifndef KNOBLY_DETAIL_WRITTEN_ANSWERS_HPP
#define KNOBLY_DETAIL_WRITTEN_ANSWERS_HPP

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <exception>
#include <optional>
#include <string>
#include <string_view>
#include <utility>
#include <variant>
#include <vector>

#include <knobly/detail/raise.hpp>
#include <knobly/detail/written/sha256.hpp>
#include <knobly/knobly.hpp>

KNOBLY_NAMESPACE_BEGIN
namespace written::detail {

/// One resolve (spec, context) and its answer: the paths sorted by code point, or empty when it failed.
struct resolve_answer {
    std::string spec;
    std::string parent_path;
    std::optional<std::vector<std::string>> paths;
    friend bool operator==(const resolve_answer&, const resolve_answer&) = default;
};

/// One read (path) and its answer: the text, or empty when it failed (a failure's message is never compared).
struct read_answer {
    std::string path;
    std::optional<std::string> text;
    friend bool operator==(const read_answer&, const read_answer&) = default;
};

/// One question a load asked and its answer. Two lists of answers compare exactly (==), never by hash.
using answer = std::variant<resolve_answer, read_answer>;

/// One resolve through the source: its paths in code point order (UTF-8 byte order is code point order), or failed
/// when the source throws (what it threw goes to `error`, when given).
inline resolve_answer resolve_through(const ::knobly::document_source& source, const std::string& spec,
                                      const std::string& parent_path, std::exception_ptr* thrown = nullptr) {
    ::knobly::sequence<std::string> paths;
    const std::exception_ptr error =
        ::knobly::detail::catch_exception([&] { paths = source.resolve(spec, ::knobly::load_context(parent_path)); });
    resolve_answer out{spec, parent_path, std::nullopt};
    if (thrown != nullptr) {
        *thrown = error;
    }
    if (!error) {
        std::vector<std::string> sorted(paths.begin(), paths.end());
        std::sort(sorted.begin(), sorted.end());
        out.paths = std::move(sorted);
    }
    return out;
}

/// One read through the source: its text, or failed when the source throws (what it threw goes to `error`, when
/// given).
inline read_answer read_through(const ::knobly::document_source& source, const std::string& path,
                                std::exception_ptr* thrown = nullptr) {
    std::string text;
    const std::exception_ptr error = ::knobly::detail::catch_exception([&] { text = source.read(path); });
    if (thrown != nullptr) {
        *thrown = error;
    }
    return error ? read_answer{path, std::nullopt} : read_answer{path, std::move(text)};
}

/// The look (spec 6.11): asks the source each question again, in order, and returns its answers now.
inline std::vector<answer> look_again(const ::knobly::document_source& source, const std::vector<answer>& answers) {
    std::vector<answer> now;
    now.reserve(answers.size());
    for (const answer& a : answers) {
        if (const auto* r = std::get_if<resolve_answer>(&a)) {
            now.emplace_back(resolve_through(source, r->spec, r->parent_path));
        } else {
            now.emplace_back(read_through(source, std::get<read_answer>(a).path));
        }
    }
    return now;
}

/// The byte encoding the version hashes (spec 6.11). Per resolve: 'R', the spec, the parent path, then 'F' (failed)
/// or 'P', the count of paths and each path. Per read: 'D', the path, then 'F' or 'T' and the text. A count is an
/// unsigned 64-bit big-endian number; a text is its UTF-8 byte length so written, then its bytes. A lone surrogate
/// (its WTF-8 form, ED A0 80 to ED BF BF: spec 2.1) is written as U+FFFD, as TextEncoder writes one.
inline std::string encode_answers(const std::vector<answer>& answers) {
    std::string out;
    const auto count = [&](std::uint64_t n) {
        for (int shift = 56; shift >= 0; shift -= 8) {
            out += static_cast<char>((n >> static_cast<unsigned>(shift)) & 0xFFU);
        }
    };
    const auto text = [&](std::string_view s) {
        std::string utf8;
        utf8.reserve(s.size());
        for (std::size_t i = 0; i < s.size(); ++i) {
            const auto byte = [&](std::size_t k) { return static_cast<unsigned char>(s[k]); };
            if (byte(i) == 0xED && i + 2 < s.size() && byte(i + 1) >= 0xA0 && byte(i + 1) <= 0xBF &&
                (byte(i + 2) & 0xC0U) == 0x80U) {
                utf8 += "\xEF\xBF\xBD";
                i += 2;
            } else {
                utf8 += s[i];
            }
        }
        count(utf8.size());
        out += utf8;
    };
    for (const answer& a : answers) {
        if (const auto* r = std::get_if<resolve_answer>(&a)) {
            out += 'R';
            text(r->spec);
            text(r->parent_path);
            if (!r->paths) {
                out += 'F';
                continue;
            }
            out += 'P';
            count(r->paths->size());
            for (const std::string& path : *r->paths) {
                text(path);
            }
        } else {
            const read_answer& d = std::get<read_answer>(a);
            out += 'D';
            text(d.path);
            if (!d.text) {
                out += 'F';
            } else {
                out += 'T';
                text(*d.text);
            }
        }
    }
    return out;
}

/// The version of a load (spec 6.11): the SHA-256, as lowercase hex, of its answers' encoding.
inline std::string version_of(const std::vector<answer>& answers) { return sha256_hex(encode_answers(answers)); }

}  // namespace written::detail
KNOBLY_NAMESPACE_END

#endif  // KNOBLY_DETAIL_WRITTEN_ANSWERS_HPP
