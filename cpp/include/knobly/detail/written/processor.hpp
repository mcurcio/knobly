// The processor and load (spec 6.2; ts/src/written/processor.ts): made once with its document source and
// extensions; load reads a root file and everything it includes into a document graph, recording what it asked the
// source (spec 6.11). watch and watch_each are in watch.hpp.
#ifndef KNOBLY_DETAIL_WRITTEN_PROCESSOR_HPP
#define KNOBLY_DETAIL_WRITTEN_PROCESSOR_HPP

#include <algorithm>
#include <exception>
#include <memory>
#include <optional>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <knobly/detail/raise.hpp>
#include <knobly/detail/written/core.hpp>
#include <knobly/detail/written/host.hpp>
#include <knobly/detail/written/shape.hpp>
#include <knobly/written.hpp>

KNOBLY_NAMESPACE_BEGIN

namespace written {

/// @throws knobly::argument_type_error given no source or a null extension
/// @throws knobly::misuse_error for an extension whose directive is not a directive name, is reserved (set,
///     snippet, use) or is taken by an earlier one
KNOBLY_API processor::processor(::knobly::written::processor_options options) : view_(new detail::processor_node()) {
    auto* state = static_cast<detail::processor_node*>(view_.get());
    if (!options.source) {
        ::knobly::detail::raise(
            ::knobly::argument_type_error(::knobly::detail::argument_type_message("processor", "source", "null")));
    }
    state->source = std::move(options.source);
    for (const std::shared_ptr<::knobly::written::extension>& extension : options.extensions) {
        if (!extension) {
            ::knobly::detail::raise(::knobly::argument_type_error(
                ::knobly::detail::argument_type_message("processor", "extensions", "null")));
        }
        const std::string name = extension->directive();
        detail::check_directive_name(name);
        const bool reserved = std::find(::knobly::written::reserved.begin(), ::knobly::written::reserved.end(), name) !=
                              ::knobly::written::reserved.end();
        const bool taken = std::any_of(state->extensions.begin(), state->extensions.end(),
                                       [&](const auto& entry) { return entry.first == name; });
        if (reserved || taken) {
            ::knobly::detail::raise(::knobly::misuse_error("extension directive name taken: " +
                                                           ::knobly::detail::quoted_for_message(name)));
        }
        state->extensions.emplace_back(name, extension);
    }
}

namespace detail {

/// A new graph over the processor's source and extensions, with `overrides` put through the check of an override
/// in order (the first refusal raises). The handle holds the graph while a load makes views and if it fails.
inline ::knobly::written::document_graph new_graph(
    const processor_node* state, const ::knobly::ordered_map<std::string, ::knobly::config_text>& overrides) {
    auto* core = new graph_core();
    ::knobly::written::document_graph graph = make_handle<::knobly::written::document_graph>(core);
    core->source = state->source;
    core->extensions = state->extensions;
    for (const auto& [name, extension] : state->extensions) {
        core->extension_names.insert(name);
    }
    for (const auto& [name, text] : overrides) {
        override_values values = check_override(core, name, text.view());
        put_override(core, name, text, std::move(values));
    }
    return graph;
}

/// What one load gave: the graph, or the read error that ended it; with the answers it got either way (spec 6.11).
struct load_result {
    std::shared_ptr<const std::vector<answer>> answers;
    std::optional<::knobly::written::document_graph> graph;
    std::optional<::knobly::read_error> error;
    std::exception_ptr thrown;  // the read error as raised, its cause nested
};

/// One load, recording every question it asked the source and the answer, in order; they fix the graph's version. A
/// read error is the result's; any other failure raises.
inline load_result load_recorded(const processor_node* state, std::string_view path,
                                 const ::knobly::ordered_map<std::string, ::knobly::config_text>& overrides) {
    ::knobly::written::document_graph graph = new_graph(state, overrides);
    graph_core* core = node_of<graph_core>(graph);
    core->loading = true;
    const std::exception_ptr error = ::knobly::detail::catch_exception([&] { read_root(core, path); });
    core->loading = false;
    load_result result;
    result.answers = std::make_shared<const std::vector<answer>>(std::exchange(core->answers, {}));
    if (error) {
        result.thrown = error;
        if (!::knobly::detail::when_caught<::knobly::read_error>(
                error, [&](const ::knobly::read_error& caught) { result.error = caught; })) {
            ::knobly::detail::rethrow(error);
        }
        return result;
    }
    core->load_answers = result.answers;  // shared, not copied: the version is hashed from them when first asked for
    result.graph = std::move(graph);
    return result;
}

}  // namespace detail

KNOBLY_API ::knobly::written::document_graph processor::load(std::string_view path) const { return load(path, {}); }

/// Each override goes through the check of an override, in order; the first refusal throws. @throws
/// knobly::read_error when the root file cannot be read
KNOBLY_API ::knobly::written::document_graph processor::load(std::string_view path,
                                                             ::knobly::written::load_options options) const {
    detail::load_result result =
        detail::load_recorded(static_cast<const detail::processor_node*>(view_.get()), path, options.overrides);
    if (result.thrown) {
        ::knobly::detail::rethrow(result.thrown);
    }
    return std::move(*result.graph);
}

}  // namespace written

KNOBLY_NAMESPACE_END

#endif  // KNOBLY_DETAIL_WRITTEN_PROCESSOR_HPP
