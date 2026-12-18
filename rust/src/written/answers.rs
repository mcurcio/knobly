//! The answers a load got from its document source (spec 6.11): every `resolve` and `read` it asked, in order, each
//! with what the source answered. They give the graph its `version` (a SHA-256 of their encoding) and a watch its
//! look: the look asks each question again and compares the answers, so a change shows through any source.

use std::sync::Arc;

use crate::io::{DocumentSource, LoadContext, PortError};

use super::sha256::sha256_hex;

/// One question a load asked its source, and the answer. A failure's message is not kept: it is never compared. A read's
/// text is shared with the document made from it (its saved text), so a graph that keeps its answers holds each text
/// once more only by reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    /// `resolve (spec, context)`: the paths sorted by code point, or `None` when it failed.
    Resolve {
        spec: String,
        parent_path: String,
        paths: Option<Vec<String>>,
    },
    /// `read (path)`: the text, or `None` when it failed.
    Read {
        path: String,
        text: Option<Arc<str>>,
    },
}

impl Answer {
    /// The answer a resolve gave: its paths sorted (a source may list them in any order; byte order on UTF-8 is code
    /// point order), or failed.
    pub(crate) fn resolve(
        spec: &str,
        parent_path: &str,
        outcome: &Result<Vec<String>, PortError>,
    ) -> Answer {
        Answer::Resolve {
            spec: spec.to_string(),
            parent_path: parent_path.to_string(),
            paths: outcome.as_ref().ok().map(|paths| {
                let mut sorted = paths.clone();
                sorted.sort();
                sorted
            }),
        }
    }

    /// The answer a read gave: its text, or failed.
    pub(crate) fn read(path: &str, outcome: &Result<Arc<str>, PortError>) -> Answer {
        Answer::Read {
            path: path.to_string(),
            text: outcome.as_ref().ok().cloned(),
        }
    }
}

/// The look (spec 6.11): ask the source each question again, in order, and return its answers now.
pub(crate) fn look_again(source: &dyn DocumentSource, answers: &[Answer]) -> Vec<Answer> {
    answers
        .iter()
        .map(|answer| match answer {
            Answer::Resolve {
                spec, parent_path, ..
            } => Answer::resolve(
                spec,
                parent_path,
                &source.resolve(spec, &LoadContext::new(parent_path.clone())),
            ),
            Answer::Read { path, .. } => {
                Answer::read(path, &source.read(path).map(Arc::<str>::from))
            }
        })
        .collect()
}

/// The version of a load (spec 6.11): the SHA-256, as lowercase hex, of [`encode`] of its answers.
pub(crate) fn version_of(answers: &[Answer]) -> String {
    sha256_hex(&encode(answers))
}

/// The bytes the version hashes. Per resolve: `R`, lp(spec), lp(parent path), then `F` (failed) or `P`, the count of
/// paths and lp(path) for each. Per read: `D`, lp(path), then `F` or `T` and lp(text). A count is an unsigned 64-bit
/// big-endian number; lp(s) is s's UTF-8 length so written, then its bytes (a Rust string is UTF-8 already, so it
/// cannot hold the lone surrogate that other bindings write as U+FFFD).
pub(crate) fn encode(answers: &[Answer]) -> Vec<u8> {
    fn count(out: &mut Vec<u8>, n: usize) {
        out.extend_from_slice(&(n as u64).to_be_bytes());
    }
    fn text(out: &mut Vec<u8>, s: &str) {
        count(out, s.len());
        out.extend_from_slice(s.as_bytes());
    }
    let mut out = Vec::new();
    for answer in answers {
        match answer {
            Answer::Resolve {
                spec,
                parent_path,
                paths,
            } => {
                out.push(b'R');
                text(&mut out, spec);
                text(&mut out, parent_path);
                match paths {
                    None => out.push(b'F'),
                    Some(paths) => {
                        out.push(b'P');
                        count(&mut out, paths.len());
                        for path in paths {
                            text(&mut out, path);
                        }
                    }
                }
            }
            Answer::Read { path, text: read } => {
                out.push(b'D');
                text(&mut out, path);
                match read {
                    None => out.push(b'F'),
                    Some(read) => {
                        out.push(b'T');
                        text(&mut out, read);
                    }
                }
            }
        }
    }
    out
}

// The tests' JSON reader (the crate has no JSON dependency); a path attribute outside an inline module resolves
// from this file's directory.
#[cfg(test)]
#[path = "../../tests/support/json.rs"]
mod test_json;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::test_json as json;
    use super::{version_of, Answer};
    use crate::io::PortError;
    use json::Json;

    fn answer_of(a: &Json) -> Answer {
        fn failed<T>() -> Result<T, PortError> {
            Err(PortError::from("failed"))
        }
        match a.get("ask").as_str() {
            "resolve" => {
                let paths = a.get("paths");
                Answer::resolve(
                    a.get("spec").as_str(),
                    a.get("parent path").as_str(),
                    &if paths.is_null() {
                        failed()
                    } else {
                        Ok(paths
                            .as_array()
                            .iter()
                            .map(|p| p.as_str().to_string())
                            .collect())
                    },
                )
            }
            _ => {
                let text = a.get("text");
                Answer::read(
                    a.get("path").as_str(),
                    &if text.is_null() {
                        failed()
                    } else {
                        Ok(Arc::from(text.as_str()))
                    },
                )
            }
        }
    }

    /// conformance/watch/version.json: every answer list, the loads' and the bare ones, gives its version. (The loads
    /// themselves are tests/watch.rs, which compares each loaded graph's version.)
    #[test]
    fn the_shared_answer_lists_give_their_versions() {
        let fixture = json::read_fixture("conformance/watch/version.json");
        let mut seen = 0;
        for section in ["loads", "answers"] {
            for case in fixture.get(section).as_array() {
                let answers: Vec<Answer> = case
                    .get("answers")
                    .as_array()
                    .iter()
                    .map(answer_of)
                    .collect();
                assert_eq!(
                    version_of(&answers),
                    case.get("version").as_str(),
                    "{}",
                    case.get("name").as_str()
                );
                seen += 1;
            }
        }
        assert!(seen >= 10, "the fixture's cases: {seen}");
    }

    #[test]
    fn a_resolve_answer_sorts_by_code_point() {
        let answer = Answer::resolve(
            "*",
            "",
            &Ok(vec![
                "\u{1F600}".into(),
                "\u{E000}".into(),
                "b".into(),
                "a".into(),
            ]),
        );
        let Answer::Resolve { paths, .. } = answer else {
            unreachable!()
        };
        assert_eq!(paths.unwrap(), vec!["a", "b", "\u{E000}", "\u{1F600}"]);
    }
}
