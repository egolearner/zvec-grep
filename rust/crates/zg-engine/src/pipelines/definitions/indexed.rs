//! Select bounded groups in the index before loading definition payloads.
use super::{check_cancelled, definition_rank, matches_relative_cpp, matches_scope, preview};
use crate::{
    EngineResult,
    api::definitions::{
        DEFAULT_DEFINITION_LIMIT, DefinitionMatch, DefinitionOptions, DefinitionResult,
    },
    domain::{EntityId, EntityMetadata, FileRecord},
    pipelines::{
        indexed_search::ranking::paths::{globs_target_non_production, symbol_path_priority},
        symbols::{
            lookup::{
                compare_symbols, describe, load_symbols, matches_path_scope, select_exact,
                suggest_exact_symbols, suggest_symbols, symbol_filter, visit_symbols,
            },
            storage::SymbolStorage,
        },
    },
    storage::{ReadView, types::StorageSearchFilter},
};
use std::{collections::BTreeMap, ops::ControlFlow};

pub(super) fn search(
    storage: &impl SymbolStorage,
    options: &DefinitionOptions,
) -> EngineResult<DefinitionResult> {
    check_cancelled(options.signal.as_ref())?;
    let filter = symbol_filter(storage, &options.globs)?;
    let limit = options.limit.unwrap_or(DEFAULT_DEFINITION_LIMIT);
    let prioritize_prod = !globs_target_non_production(&options.globs);
    storage.read_snapshot(|view| {
        check_cancelled(options.signal.as_ref())?;
        let (name, scope, mut groups) = select_exact(&options.symbol, |name, scope| {
            definition_groups(view, name, scope, &filter, options, limit, prioritize_prod)
        })?;
        // Fallback: match module/package-qualified scope against workspace file paths
        // (e.g. Go `config::New` or Rust `crate_name::mod::Type`).
        if groups.is_empty()
            && let Some(scope_str) = scope.as_deref().filter(|s| !s.is_empty())
        {
            groups = path_scoped_definition_groups(
                view,
                &name,
                scope_str,
                &filter,
                options,
                limit,
                prioritize_prod,
            )?;
        }
        let mut result = load_definitions(view, groups, limit, options)?;
        if result.matches.is_empty() {
            let mut suggestions = Vec::new();
            if scope.is_some() {
                suggestions = suggest_exact_symbols(view, &name, Some(&filter))
                    .unwrap_or_default()
                    .iter()
                    .filter_map(describe)
                    .collect();
            }
            if suggestions.is_empty() {
                suggestions = suggest_symbols(view, &name, Some(&filter))
                    .unwrap_or_default()
                    .iter()
                    .filter_map(describe)
                    .collect();
            }
            // If globs filtered out everything, also offer unscoped exact suggestions.
            if suggestions.is_empty() && !options.globs.is_empty() {
                suggestions = suggest_exact_symbols(view, &name, None)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(describe)
                    .collect();
            }
            result.suggestions = suggestions;
        }
        Ok(result)
    })
}

fn definition_groups(
    view: &ReadView<'_>,
    name: &str,
    scope: Option<&str>,
    filter: &StorageSearchFilter,
    options: &DefinitionOptions,
    limit: usize,
    prioritize_prod: bool,
) -> EngineResult<Vec<(FileRecord, Vec<EntityId>)>> {
    let mut groups = BTreeMap::new();
    let mut relative = BTreeMap::new();
    visit_symbols(
        view,
        name,
        scope,
        Some(filter),
        || check_cancelled(options.signal.as_ref()),
        |code, scope| matches_scope(code, scope) || matches_relative_cpp(code, &options.symbol),
        |id, file, code| {
            let groups = if matches_relative_cpp(code, &options.symbol) {
                &mut relative
            } else {
                &mut groups
            };
            let path_prio = if prioritize_prod {
                symbol_path_priority(file.relative_path())
            } else {
                0
            };
            let key = (path_prio, definition_rank(code), file.relative_path().clone());
            let (_, ids) = groups
                .entry(key)
                .or_insert_with(|| (file.clone(), Vec::new()));
            ids.push(id.clone());
            // Each group has at least one candidate. One extra group is
            // enough to tell whether the result was truncated.
            if groups.len() > limit + 1 {
                groups.pop_last();
            }
            ControlFlow::Continue(())
        },
    )?;
    if groups.is_empty() {
        groups = relative;
    }
    Ok(groups.into_values().collect())
}

fn path_scoped_definition_groups(
    view: &ReadView<'_>,
    name: &str,
    scope: &str,
    filter: &StorageSearchFilter,
    options: &DefinitionOptions,
    limit: usize,
    prioritize_prod: bool,
) -> EngineResult<Vec<(FileRecord, Vec<EntityId>)>> {
    let mut groups = BTreeMap::new();
    visit_symbols(
        view,
        name,
        None,
        Some(filter),
        || check_cancelled(options.signal.as_ref()),
        |_, _| true,
        |id, file, code| {
            if !matches_path_scope(file.relative_path(), scope) {
                return ControlFlow::Continue(());
            }
            let path_prio = if prioritize_prod {
                symbol_path_priority(file.relative_path())
            } else {
                0
            };
            let key = (path_prio, definition_rank(code), file.relative_path().clone());
            let (_, ids) = groups
                .entry(key)
                .or_insert_with(|| (file.clone(), Vec::new()));
            ids.push(id.clone());
            if groups.len() > limit + 1 {
                groups.pop_last();
            }
            ControlFlow::Continue(())
        },
    )?;
    Ok(groups.into_values().collect())
}

fn load_definitions(
    view: &ReadView<'_>,
    groups: Vec<(FileRecord, Vec<EntityId>)>,
    limit: usize,
    options: &DefinitionOptions,
) -> EngineResult<DefinitionResult> {
    let truncated = groups.iter().map(|(_, ids)| ids.len()).sum::<usize>() > limit;
    // Lines live in the entity payload. Only load files that can still
    // contribute a result, including ties in the file at the cutoff.
    let mut matches = Vec::new();
    for (file, ids) in groups {
        let start = matches.len();
        for batch in ids.chunks(128) {
            check_cancelled(options.signal.as_ref())?;
            let selected = batch.iter().map(|id| (id.clone(), file.clone())).collect();
            for stored in load_symbols(view, selected)? {
                if let Some(EntityMetadata::Code(code)) = stored.entity.metadata()
                    && let Some(symbol) = describe(&stored)
                {
                    matches.push(DefinitionMatch {
                        symbol,
                        symbol_kind: code.symbol_type.map(|t| t.as_str().to_owned()),
                        declaration: code.is_declaration,
                        signature: code.signature.clone(),
                        source: preview::capture(
                            options.preview,
                            code.is_declaration,
                            stored.entity.content(),
                        ),
                    });
                }
            }
            matches[start..].sort_by(|a, b| compare_symbols(&a.symbol, &b.symbol));
            matches.truncate(limit);
        }
        if matches.len() == limit {
            break;
        }
    }
    Ok(DefinitionResult {
        matches,
        indexed: true,
        truncated,
        scan_incomplete: false,
        suggestions: Vec::new(),
    })
}
