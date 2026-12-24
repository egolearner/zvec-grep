//! Exact symbol selection, candidate loading and source coordinates.
use super::{rust_modules::RustModules, storage::SymbolStorage};
use crate::{
    EngineError, EngineResult,
    api::symbols::SymbolDefinition,
    domain::{CodeMetadata, EntityId, EntityMetadata, FileRecord, Language, Range},
    pipelines::indexed_search::{
        path_filter::resolve_glob_filter,
        ranking::paths::symbol_path_priority,
    },
    storage::{
        ReadView,
        types::{StorageSearchFilter, StoredEntity},
    },
};
use std::{
    collections::{HashMap, HashSet},
    ops::ControlFlow,
    path::Path,
};

pub(crate) const MAX_SYMBOL_SUGGESTIONS: usize = 5;

pub(crate) fn split_symbol(symbol: &str) -> (String, Option<String>) {
    let (absolute, path) = symbol
        .strip_prefix("::")
        .map_or((false, symbol), |rest| (true, rest));
    let (scope, name) = match path.rsplit_once("::") {
        Some((scope, name)) => (Some(scope), name),
        // `::main` names a top-level definition; plain `main` matches any scope.
        None if absolute => (Some(""), path),
        None => (None, path),
    };
    (name.to_owned(), scope.map(|scope| scope.replace('.', "::")))
}

pub(crate) fn dotted_symbol(symbol: &str, name: &str) -> Option<(String, Option<String>)> {
    name.rsplit_once('.')
        .filter(|(scope, name)| !scope.is_empty() && !name.is_empty())
        .map(|_| split_symbol(&symbol.replace('.', "::")))
}

pub(crate) fn select_exact<T>(
    symbol: &str,
    mut select: impl FnMut(&str, Option<&str>) -> EngineResult<Vec<T>>,
) -> EngineResult<(String, Option<String>, Vec<T>)> {
    // Preserve literal dots (e.g. api::user.get) before trying dotted qualification.
    let symbol = symbol.trim();
    let (mut name, mut scope) = split_symbol(symbol);
    let mut matches = select(&name, scope.as_deref())?;
    if matches.is_empty()
        && let Some(dotted) = dotted_symbol(symbol, &name)
    {
        (name, scope) = dotted;
        matches = select(&name, scope.as_deref())?;
    }
    Ok((name, scope, matches))
}

pub(crate) fn compare_symbols(a: &SymbolDefinition, b: &SymbolDefinition) -> std::cmp::Ordering {
    a.file_path
        .cmp(&b.file_path)
        .then_with(|| a.start_line.cmp(&b.start_line))
        .then_with(|| a.name.cmp(&b.name))
}

pub(crate) fn symbol_filter(
    storage: &impl SymbolStorage,
    globs: &[crate::domain::GlobRule],
) -> EngineResult<StorageSearchFilter> {
    resolve_glob_filter(
        std::path::Path::new(""),
        globs,
        || storage.has_non_unicode_file_names(),
        false,
        || storage.list_file_paths(),
    )
}

pub(crate) fn lexical_scope(code: &CodeMetadata) -> String {
    code.scope.as_deref().unwrap_or("").replace('.', "::")
}

pub(crate) fn visit_symbols(
    storage: &ReadView<'_>,
    name: &str,
    scope: Option<&str>,
    filter: Option<&StorageSearchFilter>,
    check_cancelled: impl Fn() -> EngineResult<()>,
    matches_scope: impl Fn(&CodeMetadata, &str) -> bool,
    mut visit: impl FnMut(&EntityId, &FileRecord, &CodeMetadata) -> ControlFlow<()>,
) -> EngineResult<()> {
    if name.is_empty() {
        return Err(EngineError::invalid_argument(
            "symbol name must not be empty",
        ));
    }
    let ids = storage.find_symbol_entity_ids(name, filter)?;
    let mut modules = RustModules::default();
    'batches: for batch in ids.chunks(128) {
        check_cancelled()?;
        let mut owners: HashMap<_, _> = storage
            .fetch_code_metadata(batch)?
            .into_iter()
            .filter_map(|(id, (file_id, metadata))| {
                if metadata.symbol_name.as_deref() != Some(name) {
                    return None;
                }
                let module = scope.filter(|scope| !matches_scope(&metadata, scope));
                (module.is_none() || metadata.language == Some(Language::Rust))
                    .then_some((id, (file_id, metadata, module)))
            })
            .collect();
        let file_ids: Vec<_> = owners
            .values()
            .map(|(file_id, _, _)| *file_id)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let files = storage.fetch_files(&file_ids)?;
        for id in batch {
            if let Some((file_id, metadata, module)) = owners.remove(id)
                && let Some(file) = files
                    .get(&file_id)
                    .filter(|file| file.index_status().is_indexed())
            {
                if let Some(scope) = module
                    && !modules.matches_scope(storage, file, &metadata, scope)?
                {
                    continue;
                }
                if visit(id, file, &metadata).is_break() {
                    break 'batches;
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn load_symbols(
    storage: &ReadView<'_>,
    selected: Vec<(EntityId, FileRecord)>,
) -> EngineResult<Vec<StoredEntity>> {
    let ids: Vec<_> = selected.iter().map(|(id, _)| id.clone()).collect();
    let mut entities = storage.fetch_entities(&ids)?;
    // Selection already read and checked these records under the same store lock.
    Ok(selected
        .into_iter()
        .filter_map(|(id, file)| {
            let entity = entities.remove(&id)?;
            (entity.file_id() == file.id()).then_some(StoredEntity { entity, file })
        })
        .collect())
}

pub(crate) fn describe(stored: &StoredEntity) -> Option<SymbolDefinition> {
    let Some(EntityMetadata::Code(metadata)) = stored.entity.metadata() else {
        return None;
    };
    describe_symbol(
        metadata,
        stored.file.relative_path().as_path(),
        &stored.entity.source_range(),
    )
}

pub(crate) fn describe_symbol(
    metadata: &CodeMetadata,
    path: &Path,
    range: &Range,
) -> Option<SymbolDefinition> {
    let name = metadata
        .symbol_name
        .as_deref()
        .filter(|name| !name.is_empty())?;
    let Range::Text(range) = range else {
        return None;
    };
    Some(SymbolDefinition {
        name: match metadata.scope.as_deref().filter(|scope| !scope.is_empty()) {
            Some(scope) => format!("{scope}::{name}"),
            None => name.to_owned(),
        },
        file_path: path.to_path_buf(),
        start_line: range.start_line(),
        end_line: range.end_line(),
    })
}

/// Normalize path/module tokens so crate names (`foo_bar`) match directory names (`foo-bar`).
fn normalize_scope_segment(segment: &str) -> String {
    segment
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Matches a module/package-qualified scope (e.g. `testutil`, `config`,
/// `cometbls_light_client_types::consensus_state`) against a workspace-relative file path.
/// Used only as a fallback when exact lexical/module scope resolution returns no matches.
pub(crate) fn matches_path_scope(path: &Path, scope: &str) -> bool {
    let scope_parts: Vec<String> = scope
        .split("::")
        .map(normalize_scope_segment)
        .filter(|s| !s.is_empty())
        .collect();
    if scope_parts.is_empty() {
        return false;
    }
    let normalized_path = path.to_string_lossy().replace('\\', "/");
    let mut path_parts: Vec<String> = normalized_path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|part| {
            let stem = part.rsplit_once('.').map_or(part, |(s, _)| s);
            normalize_scope_segment(stem)
        })
        .filter(|s| !s.is_empty())
        .collect();
    // Drop trailing index/mod/lib stems so parent directory represents the module cleanly.
    if matches!(path_parts.last().map(String::as_str), Some("mod" | "lib" | "index" | "init")) {
        path_parts.pop();
    }
    if path_parts.is_empty() {
        return false;
    }
    // Scope segments must match path segments in order (allowing intermediate dirs like `src`),
    // and the last scope segment must match one of the last two path segments (file stem or parent dir).
    let Some(last_scope) = scope_parts.last() else {
        return false;
    };
    let tail_start = path_parts.len().saturating_sub(2);
    if !path_parts[tail_start..].iter().any(|p| p == last_scope) {
        return false;
    }
    let mut cursor = 0usize;
    for sp in &scope_parts {
        let Some(offset) = path_parts[cursor..].iter().position(|p| p == sp) else {
            return false;
        };
        cursor += offset + 1;
    }
    true
}

/// Smaller ranks are better; reverse containment needs a meaningful name length.
pub(crate) fn suggestion_rank(query: &str, candidate: &str) -> Option<u8> {
    let candidate = candidate.to_lowercase();
    if candidate.is_empty() {
        None
    } else if candidate == query {
        Some(0)
    } else if candidate.starts_with(query) {
        Some(1)
    } else if candidate.contains(query) {
        Some(2)
    } else if candidate.chars().count() >= 3 && query.contains(&candidate) {
        Some(3)
    } else {
        None
    }
}

/// Exact bare-name candidates for a wrong scope, ordered production-first.
pub(crate) fn suggest_exact_symbols(
    storage: &ReadView<'_>,
    name: &str,
    filter: Option<&StorageSearchFilter>,
) -> EngineResult<Vec<StoredEntity>> {
    let mut selected = Vec::new();
    visit_symbols(
        storage,
        name,
        None,
        filter,
        || Ok(()),
        |_, _| true,
        |id, file, _| {
            selected.push((id.clone(), file.clone()));
            if selected.len() == MAX_SYMBOL_SUGGESTIONS * 4 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        },
    )?;
    selected.sort_by(|a, b| {
        symbol_path_priority(a.1.relative_path())
            .cmp(&symbol_path_priority(b.1.relative_path()))
            .then_with(|| a.1.relative_path().cmp(b.1.relative_path()))
    });
    selected.truncate(MAX_SYMBOL_SUGGESTIONS);
    load_symbols(storage, selected)
}

/// Bounded best-effort suggestions, ranked by match quality then production path priority.
pub(crate) fn suggest_symbols(
    storage: &ReadView<'_>,
    name: &str,
    filter: Option<&StorageSearchFilter>,
) -> EngineResult<Vec<StoredEntity>> {
    let query = name.to_lowercase();
    // Pass original-case `name` to FTS so the `code` analyzer preserves camelCase boundaries.
    let hits = storage.search_fts(name, 100, filter)?;
    let mut seen = HashSet::new();
    let ids: Vec<_> = hits
        .into_iter()
        .map(|hit| hit.entity_id)
        .filter(|id| seen.insert(id.clone()))
        .collect();
    let mut metadata = storage.fetch_code_metadata(&ids)?;
    let mut candidates: Vec<_> = ids
        .into_iter()
        .filter_map(|id| {
            let (file_id, metadata) = metadata.remove(&id)?;
            let rank = suggestion_rank(&query, metadata.symbol_name.as_deref()?)?;
            Some((id, file_id, rank))
        })
        .collect();
    let file_ids: Vec<_> = candidates
        .iter()
        .map(|(_, file_id, _)| *file_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let files = storage.fetch_files(&file_ids)?;
    candidates.retain(|(_, file_id, _)| {
        files
            .get(file_id)
            .is_some_and(|file| file.index_status().is_indexed())
    });
    // Stable sort preserves FTS relevance within each (name-match, path-priority) bucket.
    candidates.sort_by_key(|(_, file_id, rank)| {
        let prio = files
            .get(file_id)
            .map_or(3, |f| symbol_path_priority(f.relative_path()));
        (*rank, prio)
    });
    let selected: Vec<_> = candidates
        .into_iter()
        .filter_map(|(id, file_id, _)| Some((id, files.get(&file_id)?.clone())))
        .take(MAX_SYMBOL_SUGGESTIONS)
        .collect();
    load_symbols(storage, selected)
}

/// Extract a compact 1-3 line source snippet centered on `target_line` from an indexed entity.
pub(crate) fn extract_line_snippet(
    stored: &StoredEntity,
    target_line: usize,
    context_lines: usize,
    max_chars: usize,
) -> Option<String> {
    let Range::Text(range) = stored.entity.source_range() else {
        return None;
    };
    let text = match stored.entity.content() {
        crate::domain::Content::Code(text) | crate::domain::Content::Text(text) => text.as_str(),
        crate::domain::Content::Image(_) => return None,
    };
    let start_line = range.start_line();
    if target_line < start_line {
        return None;
    }
    let rel_idx = target_line.saturating_sub(start_line);
    let lines: Vec<&str> = text.lines().collect();
    if rel_idx >= lines.len() {
        return None;
    }
    let from = rel_idx.saturating_sub(context_lines);
    let to = (rel_idx + context_lines).min(lines.len().saturating_sub(1));
    let mut out = String::new();
    for (offset, raw) in lines[from..=to].iter().enumerate() {
        let line_no = start_line + from + offset;
        let sanitized: String = raw
            .trim_end()
            .chars()
            .map(|c| if c.is_control() && c != '\t' { ' ' } else { c })
            .collect();
        let entry = format!("{line_no} | {sanitized}");
        if !out.is_empty() {
            out.push('\n');
        }
        if out.len() + entry.len() > max_chars {
            let remain = max_chars.saturating_sub(out.len());
            if remain > 1 {
                let mut truncated: String = entry.chars().take(remain - 1).collect();
                truncated.push('…');
                out.push_str(&truncated);
            }
            break;
        }
        out.push_str(&entry);
    }
    (!out.is_empty()).then_some(out)
}

/// Resolves the narrowest enclosing code symbol (`scope::name` or `name`) for each requested
/// `(relative_path, line)` pair from the indexed entities in `view`.
pub(crate) fn enclosing_symbols_in_view(
    view: &ReadView<'_>,
    file_lines: &[(std::path::PathBuf, Vec<usize>)],
) -> EngineResult<HashMap<(std::path::PathBuf, usize), String>> {
    use crate::domain::SymbolType;

    let mut out = HashMap::new();
    for (rel_path, lines) in file_lines {
        if lines.is_empty() {
            continue;
        }
        let Some(file_id) = view.file_id_for_path(rel_path)? else {
            continue;
        };
        let entities = view.entities_for_file(file_id)?;
        let mut spans: Vec<(usize, usize, u8, String)> = Vec::new();
        for entity in entities {
            let Range::Text(range) = entity.source_range() else {
                continue;
            };
            let Some(EntityMetadata::Code(code)) = entity.metadata() else {
                continue;
            };
            let Some(sym_name) = code.symbol_name.as_deref().filter(|s| !s.is_empty()) else {
                continue;
            };
            let kind_rank: u8 = match code.symbol_type {
                Some(SymbolType::Function) => 0,
                Some(SymbolType::Class | SymbolType::Interface | SymbolType::Enum) => 1,
                Some(SymbolType::Module) => 2,
                _ => 3,
            };
            let display_name = match code.scope.as_deref().filter(|s| !s.is_empty()) {
                Some(scope) => format!("{scope}::{sym_name}"),
                None => sym_name.to_owned(),
            };
            spans.push((range.start_line(), range.end_line(), kind_rank, display_name));
        }
        if spans.is_empty() {
            continue;
        }
        for &line in lines {
            let best = spans
                .iter()
                .filter(|(start, end, kind_rank, _)| {
                    *start <= line && line <= *end && (*kind_rank <= 2 || end > start)
                })
                .min_by_key(|(start, end, kind_rank, _)| (end.saturating_sub(*start), *kind_rank));
            if let Some((start, _, _, name)) = best
                && line > *start
            {
                out.insert((rel_path.clone(), line), name.clone());
            }
        }
    }
    Ok(out)
}
