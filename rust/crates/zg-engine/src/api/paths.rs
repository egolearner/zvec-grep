//! Current file-path lookup without an index or model.

use std::path::{Path, PathBuf};

use super::context::options::QueryFilter;
use crate::domain::GlobRule;

/// Priority tier for ordering symbol definitions, call sites, and search results:
/// production code (0) precedes generated/dependency (1), examples/fixtures (2), and tests (3).
#[must_use]
pub fn symbol_path_priority(path: &Path) -> u8 {
    crate::pipelines::indexed_search::ranking::paths::symbol_path_priority(path)
}

/// Returns true when every positive glob rule explicitly targets non-production paths.
#[must_use]
pub fn globs_target_non_production(globs: &[GlobRule]) -> bool {
    crate::pipelines::indexed_search::ranking::paths::globs_target_non_production(globs)
}

#[derive(Clone, Debug, Default)]
pub struct PathsOptions {
    /// Exact file name, workspace-relative path suffix, or absolute path.
    pub query: String,
    /// Finds the nearest owning workspace; absent uses the current directory.
    pub root: Option<PathBuf>,
    /// Maximum paths to return, defaulting to 10.
    pub limit: Option<usize>,
    /// Intersects the workspace's saved scanning rules.
    pub filter: QueryFilter,
    pub signal: Option<tokio_util::sync::CancellationToken>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PathsResult {
    pub root: PathBuf,
    /// Workspace-relative paths, with exact paths before suffix matches.
    pub paths: Vec<PathBuf>,
    pub truncated: bool,
}

/// Current evidence for a path-shaped query, without indexed or vector retrieval.
#[derive(Clone, Debug, PartialEq)]
pub enum PathLookupResult {
    Files(PathsResult),
    Text(Box<super::context::ContextResult>),
}
