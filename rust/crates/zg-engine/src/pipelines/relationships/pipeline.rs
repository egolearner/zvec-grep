//! Match canonical symbols, read selected edges, and assemble bounded result groups.

use std::{
    collections::{HashMap, HashSet},
    ops::ControlFlow,
    path::PathBuf,
};

use tokio_util::sync::CancellationToken;

use crate::{
    EngineError, EngineResult,
    api::relationships::{
        MAX_SYMBOL_MATCHES, PossibleCallSite, RelationshipEdge, RelationshipOptions,
        RelationshipResult, SymbolRelationships,
    },
    domain::{Entity, EntityId, EntityMetadata, FileEdge, FileRecord, GraphEdgeKind, Range},
    pipelines::{
        indexed_search::ranking::paths::{globs_target_non_production, symbol_path_priority},
        symbols::{
            lookup::{
                compare_symbols, describe, extract_line_snippet, lexical_scope, load_symbols,
                matches_path_scope, select_exact, suggest_exact_symbols, suggest_symbols,
                symbol_filter, visit_symbols,
            },
            storage::SymbolStorage,
        },
    },
    storage::{
        ReadView,
        graph::Direction,
        types::{StorageSearchFilter, StoredEntity},
    },
};

const ENDPOINT_BATCH_SIZE: usize = 256;
const MAX_POSSIBLE_CALL_SITES: usize = 8;
const CALL_SITE_SNIPPET_MAX_CHARS: usize = 260;

fn check_cancelled(signal: Option<&CancellationToken>) -> EngineResult<()> {
    if signal.is_some_and(CancellationToken::is_cancelled) {
        return Err(EngineError::cancelled("relationship query was cancelled"));
    }
    Ok(())
}

pub(super) fn query_symbols(
    storage: &impl SymbolStorage,
    options: &RelationshipOptions,
    direction: Direction,
) -> EngineResult<RelationshipResult> {
    check_cancelled(options.signal.as_ref())?;
    let filter = symbol_filter(storage, &options.globs)?;
    let prioritize_prod = !globs_target_non_production(&options.globs);
    let mut result = collect_relationships(storage, Some(&filter), options, direction, prioritize_prod)?;
    result.matches.sort_by(|a, b| {
        if prioritize_prod {
            symbol_path_priority(&a.symbol.file_path)
                .cmp(&symbol_path_priority(&b.symbol.file_path))
                .then_with(|| compare_symbols(&a.symbol, &b.symbol))
        } else {
            compare_symbols(&a.symbol, &b.symbol)
        }
    });
    Ok(result)
}

fn collect_relationships(
    storage: &impl SymbolStorage,
    filter: Option<&StorageSearchFilter>,
    options: &RelationshipOptions,
    direction: Direction,
    prioritize_prod: bool,
) -> EngineResult<RelationshipResult> {
    check_cancelled(options.signal.as_ref())?;
    // Selection reads metadata, file records and bodies together: file_id alone
    // cannot detect a same-ID rewrite between these steps.
    let (name, scope, mut definitions) = storage.read_snapshot(|view| {
        check_cancelled(options.signal.as_ref())?;
        view.ensure_graph()?;
        select_exact(&options.symbol, |name, scope| {
            find_symbols(view, name, scope, filter)
        })
    })?;
    if definitions.is_empty()
        && let Some(scope_str) = scope.as_deref().filter(|s| !s.is_empty())
    {
        definitions = storage.read_snapshot(|view| {
            check_cancelled(options.signal.as_ref())?;
            find_path_scoped_symbols(view, &name, scope_str, filter)
        })?;
    }
    let definitions = prefer_definitions(definitions);
    let mut matches = Vec::new();
    for stored in &definitions {
        check_cancelled(options.signal.as_ref())?;
        // Keep the root recheck, edges, every visibility batch and endpoint
        // descriptions together. Writers may run between definitions, never
        // between reading an edge and checking its endpoints.
        if let Some(group) = storage.read_snapshot(|view| {
            check_cancelled(options.signal.as_ref())?;
            collect_match(
                view,
                stored,
                options.limit.unwrap_or(20),
                direction,
                options.kinds.as_deref(),
                prioritize_prod,
                options.signal.as_ref(),
            )
        })? {
            matches.push(group);
        }
    }
    // Stored definitions may lack text coordinates and be impossible to describe.
    // Only usable matches should suppress suggestions, including exact-name suggestions.
    let mut suggestions = Vec::new();
    if matches.is_empty() {
        if scope.is_some() {
            suggestions = storage
                .read_snapshot(|view| suggest_exact_symbols(view, &name, filter))
                .unwrap_or_default()
                .iter()
                .filter_map(describe)
                .collect();
        }
        if suggestions.is_empty() {
            // Suggestions are optional: FTS syntax/storage errors must not turn
            // a successful exact lookup with no usable matches into a failed query.
            suggestions = storage
                .read_snapshot(|view| suggest_symbols(view, &name, filter))
                .unwrap_or_default()
                .iter()
                .filter_map(describe)
                .collect();
        }
    }
    Ok(RelationshipResult {
        matches,
        suggestions,
    })
}

/// Drops the pure declarations among equally named definitions.
///
/// A C++ member is a prototype in the header and a bounded body in the
/// implementation file, so the workspace holds two entities under one name.
/// A declaration states no calls of its own — its node would answer every edge
/// list with an empty one — and the repository already treats it as the
/// weaker location for name-based binding, so a query reports the definition
/// and leaves the prototype out. A workspace that holds only the declaration
/// still answers, since that is the one known location.
///
/// The name is the symbol, not the statement: an in-class prototype and the
/// out-of-class body written in one file are one implementation, and reporting
/// them apart would answer one implementation twice.
fn prefer_definitions(definitions: Vec<StoredEntity>) -> Vec<StoredEntity> {
    let is_declaration = |stored: &StoredEntity| {
        matches!(
            stored.entity.metadata(),
            Some(EntityMetadata::Code(metadata)) if metadata.is_declaration
        )
    };
    let has_body = definitions.iter().any(|stored| !is_declaration(stored));
    definitions
        .into_iter()
        .filter(|stored| !has_body || !is_declaration(stored))
        .collect()
}

fn collect_match(
    storage: &ReadView<'_>,
    stored: &StoredEntity,
    limit: usize,
    direction: Direction,
    kinds: Option<&[GraphEdgeKind]>,
    prioritize_prod: bool,
    signal: Option<&CancellationToken>,
) -> EngineResult<Option<SymbolRelationships>> {
    let id = stored.entity.id();
    let current = get_entities(storage, std::slice::from_ref(id))?
        .remove(id)
        .filter(|current| current.file.index_status().is_indexed());
    // Entity IDs do not encode metadata or the containing file's revision.
    // Skip roots changed since selection rather than mix their old description
    // with newer edges. A later query can select the updated definition.
    if current.as_ref() != Some(stored) {
        return Ok(None);
    }
    let Some(symbol) = describe(stored) else {
        return Ok(None);
    };
    // Fetch a wider candidate window before prioritizing production call sites over
    // tests/fixtures so alphabetical test paths do not crowd out production callers.
    let candidate_limit = if prioritize_prod {
        limit.saturating_mul(4).clamp(limit.saturating_add(1), 120)
    } else {
        limit.saturating_add(1)
    };
    let mut edges = neighborhood(
        storage,
        id.as_str(),
        direction,
        kinds,
        candidate_limit,
        signal,
    )?;
    let truncated = edges.len() > limit;
    if prioritize_prod && edges.len() > 1 {
        edges.sort_by(|(a_edge, a_path), (b_edge, b_path)| {
            symbol_path_priority(a_path)
                .cmp(&symbol_path_priority(b_path))
                .then_with(|| a_path.cmp(b_path))
                .then_with(|| a_edge.line.cmp(&b_edge.line))
                .then_with(|| a_edge.column.cmp(&b_edge.column))
        });
    }
    edges.truncate(limit);

    // Cache only within this definition's snapshot, including self-loops.
    let mut symbols = HashMap::from([(id.clone(), Some(symbol.clone()))]);
    let targets: Vec<_> = edges
        .iter()
        .map(|(edge, _)| {
            EntityId::from_string(if edge.source == id.as_str() {
                edge.target.clone()
            } else {
                edge.source.clone()
            })
        })
        .collect();
    let missing: Vec<_> = targets
        .iter()
        .filter(|target| !symbols.contains_key(*target))
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    check_cancelled(signal)?;
    let endpoints = get_entities(storage, &missing)?;
    check_cancelled(signal)?;
    for endpoint_id in missing {
        symbols.insert(
            endpoint_id.clone(),
            endpoints.get(&endpoint_id).and_then(describe),
        );
    }

    let rendered_edges: Vec<RelationshipEdge> = edges
        .into_iter()
        .zip(targets)
        .map(|((edge, file_path), target)| {
            let source_entity = if edge.source == id.as_str() {
                Some(stored)
            } else {
                endpoints.get(&EntityId::from_string(edge.source.clone()))
            };
            let snippet = edge
                .line
                .zip(source_entity)
                .and_then(|(line, ent)| extract_line_snippet(ent, line, 1, CALL_SITE_SNIPPET_MAX_CHARS));
            RelationshipEdge {
                kind: edge.kind,
                direction: if edge.source == edge.target {
                    Direction::Both
                } else if edge.source == id.as_str() {
                    Direction::Out
                } else {
                    Direction::In
                },
                file_path,
                symbol: symbols.get(&target).cloned().flatten(),
                line: edge.line,
                column: edge.column,
                snippet,
            }
        })
        .collect();

    // When static graph resolution found zero incoming callers (common with dynamic
    // dispatch, DI singletons, path-aliased imports, or interfaces), surface bounded
    // production-first textual call-site candidates explicitly marked as unresolved.
    let possible_call_sites = if direction == Direction::In && rendered_edges.is_empty() {
        find_possible_call_sites(storage, stored, prioritize_prod, signal).unwrap_or_default()
    } else {
        Vec::new()
    };

    Ok(Some(SymbolRelationships {
        symbol,
        truncated,
        edges: rendered_edges,
        possible_call_sites,
    }))
}

fn find_possible_call_sites(
    storage: &ReadView<'_>,
    defined: &StoredEntity,
    prioritize_prod: bool,
    signal: Option<&CancellationToken>,
) -> EngineResult<Vec<PossibleCallSite>> {
    let Some(EntityMetadata::Code(meta)) = defined.entity.metadata() else {
        return Ok(Vec::new());
    };
    let Some(name) = meta.symbol_name.as_deref() else {
        return Ok(Vec::new());
    };
    // Skip short or generic names to keep unresolved candidates high-signal.
    if name.len() < 5 {
        return Ok(Vec::new());
    }
    check_cancelled(signal)?;
    // Preserve camelCase boundaries for the `code` FTS analyzer.
    let hits = storage.search_fts(name, 80, None)?;
    let mut seen_ids = HashSet::new();
    let ids: Vec<EntityId> = hits
        .into_iter()
        .map(|h| h.entity_id)
        .filter(|id| id != defined.entity.id() && seen_ids.insert(id.clone()))
        .collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let metadata_map = storage.fetch_code_metadata(&ids)?;
    let file_ids: Vec<_> = metadata_map
        .values()
        .map(|(fid, _)| *fid)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let files = storage.fetch_files(&file_ids)?;
    let mut ordered: Vec<(u8, EntityId, FileRecord)> = ids
        .into_iter()
        .filter_map(|id| {
            let (fid, _) = metadata_map.get(&id)?;
            let file = files.get(fid)?;
            if !file.index_status().is_indexed() {
                return None;
            }
            let prio = if prioritize_prod {
                symbol_path_priority(file.relative_path())
            } else {
                0
            };
            Some((prio, id, file.clone()))
        })
        .collect();
    ordered.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.2.relative_path().cmp(b.2.relative_path()))
    });
    let selected: Vec<(EntityId, FileRecord)> = ordered
        .into_iter()
        .take(24)
        .map(|(_, id, file)| (id, file))
        .collect();
    let loaded = load_symbols(storage, selected)?;
    let mut out = Vec::new();
    let mut seen_sites = HashSet::new();
    for ent in &loaded {
        check_cancelled(signal)?;
        let Range::Text(range) = ent.entity.source_range() else {
            continue;
        };
        let text = match ent.entity.content() {
            crate::domain::Content::Code(text) | crate::domain::Content::Text(text) => text.as_str(),
            crate::domain::Content::Image(_) => continue,
        };
        let ent_symbol = describe(ent);
        for (idx, line_text) in text.lines().enumerate() {
            let line_no = range.start_line() + idx;
            if !looks_like_call_site(line_text, name) {
                continue;
            }
            let path = ent.file.relative_path().to_path_buf();
            if !seen_sites.insert((path.clone(), line_no)) {
                continue;
            }
            if let Some(snippet) =
                extract_line_snippet(ent, line_no, 0, CALL_SITE_SNIPPET_MAX_CHARS)
            {
                out.push(PossibleCallSite {
                    file_path: path,
                    line: line_no,
                    symbol: ent_symbol.clone(),
                    snippet,
                });
                if out.len() >= MAX_POSSIBLE_CALL_SITES {
                    return Ok(out);
                }
            }
        }
    }
    Ok(out)
}

fn looks_like_call_site(line: &str, name: &str) -> bool {
    let trimmed = line.trim_start();
    // Skip comments and declaration headers.
    if trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || trimmed.starts_with('#')
        || trimmed.starts_with("def ")
        || trimmed.starts_with("func ")
        || trimmed.starts_with("fn ")
        || trimmed.starts_with("function ")
        || trimmed.starts_with("public ")
        || trimmed.starts_with("private ")
        || trimmed.starts_with("protected ")
        || trimmed.starts_with("import ")
        || trimmed.starts_with("from ")
    {
        return false;
    }
    let bytes = line.as_bytes();
    let mut offset = 0;
    while let Some(pos) = line[offset..].find(name) {
        let abs = offset + pos;
        let end = abs + name.len();
        let left_ok = abs == 0
            || !bytes[abs - 1].is_ascii_alphanumeric() && bytes[abs - 1] != b'_';
        let after = line[end..].trim_start();
        let right_is_call = after.starts_with('(') || after.starts_with('<');
        if left_ok && right_is_call {
            return true;
        }
        offset = end;
    }
    false
}

/// Resolve bounded roots and reuse their checked file records while hydrating.
pub(super) fn find_symbols(
    storage: &ReadView<'_>,
    name: &str,
    scope: Option<&str>,
    filter: Option<&StorageSearchFilter>,
) -> EngineResult<Vec<StoredEntity>> {
    let selected = select_symbols(storage, name, scope, filter, MAX_SYMBOL_MATCHES + 1)?;
    if selected.len() > MAX_SYMBOL_MATCHES {
        return Err(EngineError::invalid_argument(format!(
            "symbol query matches more than {MAX_SYMBOL_MATCHES} indexed definitions; use a narrower scope::name or glob filter",
        )));
    }
    load_symbols(storage, selected)
}

fn find_path_scoped_symbols(
    storage: &ReadView<'_>,
    name: &str,
    scope: &str,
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
            if matches_path_scope(file.relative_path(), scope) {
                selected.push((id.clone(), file.clone()));
                if selected.len() > MAX_SYMBOL_MATCHES {
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        },
    )?;
    if selected.len() > MAX_SYMBOL_MATCHES {
        return Err(EngineError::invalid_argument(format!(
            "symbol query matches more than {MAX_SYMBOL_MATCHES} indexed definitions; use a narrower scope::name or glob filter",
        )));
    }
    load_symbols(storage, selected)
}

fn select_symbols(
    storage: &ReadView<'_>,
    name: &str,
    scope: Option<&str>,
    filter: Option<&StorageSearchFilter>,
    limit: usize,
) -> EngineResult<Vec<(EntityId, FileRecord)>> {
    let mut selected = Vec::new();
    visit_symbols(
        storage,
        name,
        scope,
        filter,
        || Ok(()),
        |code, scope| lexical_scope(code) == scope,
        |id, file, _| {
            selected.push((id.clone(), file.clone()));
            if selected.len() == limit {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        },
    )?;
    Ok(selected)
}

/// Filter resolved edges by endpoint visibility before applying the limit.
fn neighborhood(
    storage: &ReadView<'_>,
    id: &str,
    direction: Direction,
    kinds: Option<&[GraphEdgeKind]>,
    limit: usize,
    signal: Option<&CancellationToken>,
) -> EngineResult<Vec<(FileEdge, PathBuf)>> {
    check_cancelled(signal)?;
    storage.neighborhood(id, direction, kinds, |rows| {
        let mut edges = Vec::new();
        let mut hydration_size = limit.clamp(1, ENDPOINT_BATCH_SIZE);
        let mut checked = HashSet::new();
        let mut visible = HashMap::new();
        while edges.len() < limit {
            check_cancelled(signal)?;
            let mut batch = Vec::with_capacity(hydration_size);
            for _ in 0..hydration_size {
                check_cancelled(signal)?;
                let Some(edge) = rows.next() else { break };
                batch.push(edge?);
                check_cancelled(signal)?;
            }
            if batch.is_empty() {
                break;
            }
            // SQLite can be ahead of zvec after a failed write. Filter both
            // endpoints before counting a row toward the requested limit.
            let ids: Vec<_> = batch
                .iter()
                .flat_map(|edge| [&edge.source, &edge.target])
                .map(|id| EntityId::from_string(id.clone()))
                .filter(|id| checked.insert(id.clone()))
                .collect();
            visible.extend(endpoint_paths(storage, &ids)?);
            check_cancelled(signal)?;
            let before = edges.len();
            let remaining = limit - before;
            edges.extend(
                batch
                    .into_iter()
                    .filter_map(|edge| {
                        let path = visible.get(&EntityId::from_string(edge.source.clone()))?;
                        visible.get(&EntityId::from_string(edge.target.clone()))?;
                        Some((edge, path.clone()))
                    })
                    .take(remaining),
            );
            // Avoid reading unused endpoints, but grow batches across invisible stretches.
            hydration_size = if edges.len() == before {
                hydration_size.saturating_mul(2).min(ENDPOINT_BATCH_SIZE)
            } else {
                (limit - edges.len()).clamp(1, ENDPOINT_BATCH_SIZE)
            };
        }
        Ok(edges)
    })
}

fn get_entities(
    storage: &ReadView<'_>,
    ids: &[EntityId],
) -> EngineResult<HashMap<EntityId, StoredEntity>> {
    let entities = storage.fetch_entities(ids)?;
    let file_ids = entities
        .values()
        .map(Entity::file_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let files = storage.fetch_files(&file_ids)?;
    Ok(entities
        .into_iter()
        .filter_map(|(id, entity)| {
            let file = files.get(&entity.file_id())?;
            Some((
                id,
                StoredEntity {
                    entity,
                    file: file.clone(),
                },
            ))
        })
        .collect())
}

fn endpoint_paths(
    storage: &ReadView<'_>,
    ids: &[EntityId],
) -> EngineResult<HashMap<EntityId, PathBuf>> {
    Ok(storage
        .visible_endpoint_files(ids)?
        .into_iter()
        .map(|(id, file)| (id, file.relative_path().to_path_buf()))
        .collect())
}
