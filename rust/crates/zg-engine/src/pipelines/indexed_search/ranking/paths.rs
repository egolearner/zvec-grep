//! Conservative path priors over workspace-relative components.
use std::path::Path;

use super::query::QueryFeatures;
use crate::{api::context::options::QueryFilter, domain::GlobRule};

#[derive(Clone, Copy, Debug, Default)]
// These independent features may all apply at once.
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct Roles {
    pub(crate) tests: bool,
    pub(crate) dependency: bool,
    pub(crate) example: bool,
    pub(crate) generated: bool,
}

impl Roles {
    pub(crate) fn from_path(path: &str) -> Self {
        let normalized = path.replace('\\', "/");
        let orig_file = normalized
            .rsplit('/')
            .find(|s| !s.is_empty())
            .unwrap_or_default();
        let orig_stem = orig_file
            .rsplit_once('.')
            .map_or(orig_file, |(stem, _)| stem);
        let camel_test_name = (orig_stem.ends_with("Test") && orig_stem.len() > 4)
            || (orig_stem.ends_with("Tests") && orig_stem.len() > 5)
            || (orig_stem.ends_with("Spec") && orig_stem.len() > 4)
            || (orig_stem.starts_with("Test")
                && orig_stem
                    .as_bytes()
                    .get(4)
                    .is_some_and(u8::is_ascii_uppercase));

        let lower = normalized.to_lowercase();
        let parts = lower
            .split('/')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>();
        let file = parts.last().copied().unwrap_or_default();
        let directories = parts
            .get(..parts.len().saturating_sub(1))
            .unwrap_or_default();
        let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
        Self {
            tests: directories.iter().any(|s| {
                matches!(
                    *s,
                    "test"
                        | "tests"
                        | "__tests__"
                        | "spec"
                        | "specs"
                        | "e2e"
                        | "jest"
                        | "testutil"
                        | "testdata"
                )
            }) || file.contains(".test.")
                || file.contains(".spec.")
                || file.contains("-test.")
                || file.contains("-spec.")
                || stem.ends_with("_test")
                || stem.ends_with("-test")
                || stem.ends_with("-spec")
                || file.starts_with("test_")
                || stem == "test"
                || camel_test_name,
            dependency: directories.iter().any(|s| {
                matches!(
                    *s,
                    "vendor" | "thirdparty" | "third_party" | "third-party" | "node_modules"
                )
            }),
            example: directories.iter().any(|s| {
                matches!(
                    *s,
                    "example" | "examples" | "fixtures" | "__fixtures__" | "mocks" | "__mocks__"
                )
            }),
            // Do not infer generated code from dist/, build/, or .d.ts alone.
            generated: file.contains(".generated.")
                || file.ends_with(".pb.go")
                || file.ends_with(".g.cs"),
        }
    }

    /// Lower rank means higher production-code priority for symbol and graph results.
    pub(crate) fn symbol_priority(self) -> u8 {
        if self.tests {
            3
        } else if self.example {
            2
        } else if self.generated || self.dependency {
            1
        } else {
            0
        }
    }

    pub(super) fn overrides(query: &QueryFeatures, filter: &QueryFilter) -> Self {
        let included = filter
            .globs
            .iter()
            .filter(|r| !r.pattern.starts_with('!'))
            .map(|r| Self::from_path(&r.pattern))
            .collect::<Vec<_>>();
        let explicit = query
            .paths
            .iter()
            .map(|path| Self::from_path(path))
            .collect::<Vec<_>>();
        Self {
            tests: explicit.iter().any(|r| r.tests)
                || query.tests
                || (!included.is_empty() && included.iter().all(|r| r.tests)),
            dependency: explicit.iter().any(|r| r.dependency)
                || query.dependencies
                || (!included.is_empty() && included.iter().all(|r| r.dependency)),
            example: explicit.iter().any(|r| r.example)
                || query.examples
                || (!included.is_empty() && included.iter().all(|r| r.example)),
            generated: explicit.iter().any(|r| r.generated)
                || query.generated
                || (!included.is_empty() && included.iter().all(|r| r.generated)),
        }
    }

    pub(super) fn factor(self, overrides: Self) -> f64 {
        [
            (self.tests && !overrides.tests, 0.65_f64),
            (self.dependency && !overrides.dependency, 0.60),
            (self.example && !overrides.example, 0.75),
            (self.generated && !overrides.generated, 0.55),
        ]
        .into_iter()
        .filter(|(active, _)| *active)
        .map(|(_, factor)| factor)
        .fold(1.0, f64::min)
    }

    pub(super) fn names(self) -> Vec<String> {
        [
            (self.tests, "test"),
            (self.dependency, "dependency"),
            (self.example, "example"),
            (self.generated, "generated"),
        ]
        .into_iter()
        .filter(|(active, _)| *active)
        .map(|(_, name)| name.to_owned())
        .collect()
    }
}

/// Priority tier for ordering symbol definitions, relationship endpoints, and code search hits:
/// production code (0) precedes generated/dependency (1), examples/fixtures/docs/benchmarks (2), and tests (3).
pub(crate) fn symbol_path_priority(path: &Path) -> u8 {
    let raw = path.to_string_lossy();
    let base = Roles::from_path(&raw).symbol_priority();
    if base > 0 {
        return base;
    }
    let normalized = raw.replace('\\', "/").to_lowercase();
    let parts: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
    let file = parts.last().copied().unwrap_or_default();
    let dirs = parts.get(..parts.len().saturating_sub(1)).unwrap_or_default();
    let is_doc_or_bench = dirs.iter().any(|d| {
        matches!(
            *d,
            "doc" | "docs" | "man" | "benchmark" | "benchmarks" | "bench" | "benches"
        )
    }) || file.ends_with(".md")
        || file.ends_with(".rst")
        || file.ends_with(".adoc")
        || file.ends_with(".txt");
    if is_doc_or_bench { 2 } else { 0 }
}

/// Returns true when every positive glob rule explicitly targets non-production paths.
pub(crate) fn globs_target_non_production(globs: &[GlobRule]) -> bool {
    let mut saw_positive = false;
    for rule in globs {
        if rule.pattern.starts_with('!') {
            continue;
        }
        saw_positive = true;
        if Roles::from_path(&rule.pattern).symbol_priority() == 0 {
            return false;
        }
    }
    saw_positive
}
