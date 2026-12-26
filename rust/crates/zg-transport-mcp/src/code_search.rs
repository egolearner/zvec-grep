//! Structured, bounded, production-prioritized code search combining native ripgrep,
//! indexed symbol definitions, resolved call-graph callers, AST enclosing-symbol labels,
//! and precision-preserving zero-match rescue.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use rmcp::{
    ErrorData, RoleServer,
    model::{CallToolResult, ContentBlock},
    service::RequestContext,
};
use schemars::JsonSchema;
use serde::Deserialize;
use zg_engine::{
    ZvecGrep,
    api::{
        context::{
            ContextOptions, ContextResult,
            options::RgOptions,
            result::ContentRange,
        },
        definitions::{DefinitionMatch, DefinitionOptions, DefinitionPreview, DefinitionSource},
        index::options::GlobRule,
        paths::{globs_target_non_production, symbol_path_priority},
        relationships::{Direction, GraphEdgeKind, RelationshipOptions},
    },
};

use crate::{IndexOperationProvider, error_result, request};

const DEFAULT_MAX_MATCHES: usize = 100;
const HARD_MAX_MATCHES: usize = 120;
const MAX_RG_CANDIDATES: usize = 600;
const MAX_OUTPUT_BYTES: usize = 14_000;
const MAX_DEF_SNIPPET_LINES: usize = 14;
const MAX_DEF_HEADER_BYTES: usize = 1_600;
const MAX_CALLERS_IN_HEADER: usize = 5;
const CALLER_CANDIDATE_LIMIT: usize = 25;
const MAX_LINE_CHARS: usize = 260;
const MIN_SYMBOL_ENRICH_LEN: usize = 5;
const MAX_ENCLOSING_LOOKUP_FILES: usize = 30;

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodeSearchInput {
    /// Absolute workspace root visible to the daemon.
    #[schemars(length(min = 1, max = 1024))]
    pub root: String,
    /// Literal text or regular expression to search for.
    #[schemars(length(min = 1, max = 1024))]
    pub query: String,
    /// Optional include/exclude file patterns (supports globs, directory prefixes, and git `:(exclude)`).
    #[serde(default)]
    pub file_patterns: Vec<String>,
    /// Case-sensitive matching when true; defaults to case-insensitive.
    #[serde(default)]
    pub case_sensitive: bool,
    /// Interpret `query` as a regular expression when true; defaults to literal text.
    #[serde(default)]
    pub regex: bool,
    /// Maximum matching lines to return (default 100, max 120).
    #[serde(default)]
    pub max_matches: Option<usize>,
    /// Include resolved production callers from the graph index when available (default true).
    #[serde(default = "default_true")]
    pub include_graph: bool,
}

pub(crate) struct TranslatedPatterns {
    pub(crate) rg_globs: Vec<String>,
    pub(crate) glob_rules: Vec<GlobRule>,
    /// True when explicit positive literal file/dir paths were provided and NONE exist on disk.
    pub(crate) all_literal_paths_missing: bool,
}

/// Normalizes git pathspec directory wildcards (`*/foo`, `a/*/b`) to recursive globs (`**/foo`, `a/**/b`)
/// and expands `dir/*suffix` to also include `dir/**/*suffix`, matching git pathspec `*` semantics
/// where `*` matches across `/`.
fn expand_git_glob_variants(pattern: &str) -> Vec<String> {
    let mut normalized = if let Some(rest) = pattern.strip_prefix("*/") {
        format!("**/{rest}")
    } else {
        pattern.to_owned()
    };
    while normalized.contains("/*/") {
        normalized = normalized.replace("/*/", "/**/");
    }
    let mut out = vec![normalized.clone()];
    if let Some((prefix, last)) = normalized.rsplit_once('/')
        && !prefix.is_empty()
        && !prefix.ends_with("/**")
        && prefix != "**"
        && last.contains('*')
        && !last.starts_with("**")
    {
        out.push(format!("{prefix}/**/{last}"));
    }
    out
}

/// Escapes unescaped `{` characters that do not begin a valid `{m}`, `{m,}`, or `{m,n}` quantifier
/// so PCRE2-style patterns such as `nats.Client{` compile under Rust's regex engine.
fn escape_lone_braces(pattern: &str) -> Option<String> {
    let bytes = pattern.as_bytes();
    let mut out = String::with_capacity(pattern.len() + 4);
    let mut changed = false;
    let mut i = 0;
    let mut escaped = false;
    while i < bytes.len() {
        let ch = pattern[i..].chars().next()?;
        let clen = ch.len_utf8();
        if escaped {
            out.push(ch);
            escaped = false;
            i += clen;
            continue;
        }
        if ch == '\\' {
            out.push(ch);
            escaped = true;
            i += clen;
            continue;
        }
        if ch == '{' {
            // Check if this `{` starts a valid quantifier `{d}`, `{d,}`, or `{d,d}`.
            let rest = &bytes[i + 1..];
            let mut j = 0;
            while j < rest.len() && rest[j].is_ascii_digit() {
                j += 1;
            }
            let has_first = j > 0;
            let mut is_quant = false;
            if has_first && j < rest.len() {
                if rest[j] == b'}' {
                    is_quant = true;
                } else if rest[j] == b',' {
                    j += 1;
                    while j < rest.len() && rest[j].is_ascii_digit() {
                        j += 1;
                    }
                    if j < rest.len() && rest[j] == b'}' {
                        is_quant = true;
                    }
                }
            }
            if !is_quant {
                out.push_str("\\{");
                changed = true;
                i += 1;
                continue;
            }
        }
        out.push(ch);
        i += clen;
    }
    changed.then_some(out)
}

/// Escapes regex metacharacters within each `|`-delimited branch so malformed alternations
/// such as `model.Forward(|.Forward(next` still match literally.
fn literal_alternation_regex(pattern: &str) -> String {
    pattern
        .split('|')
        .filter(|branch| !branch.is_empty())
        .map(|branch| {
            let mut esc = String::with_capacity(branch.len() + 4);
            for ch in branch.chars() {
                if matches!(
                    ch,
                    '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '^' | '$'
                ) {
                    esc.push('\\');
                }
                esc.push(ch);
            }
            esc
        })
        .collect::<Vec<_>>()
        .join("|")
}

/// Translates git-style pathspecs and globs into unified ripgrep globs (OR-unioned across positive rules)
/// and engine `GlobRule`s. Using globs for all entries avoids ripgrep's intersection between positional
/// paths and `-g` globs as well as hard errors when one of several candidate file paths does not exist.
pub(crate) fn translate_file_patterns(root: &Path, patterns: &[String]) -> TranslatedPatterns {
    let mut rg_globs = Vec::new();
    let mut glob_rules = Vec::new();
    let mut literal_positive_count = 0usize;
    let mut literal_existing_count = 0usize;
    let mut has_positive_glob = false;

    for raw in patterns {
        let p = raw.trim().replace('\\', "/");
        if p.is_empty()
            || p.contains('\n')
            || p.contains('"')
            || p.split('/').any(|seg| seg == "..")
        {
            continue;
        }
        if let Some(rest) = p
            .strip_prefix(":(exclude)")
            .or_else(|| p.strip_prefix(":!"))
            .or_else(|| p.strip_prefix('!'))
        {
            let rest = rest.trim_start_matches("./");
            if rest.is_empty() {
                continue;
            }
            let variants = if rest.ends_with('/') {
                vec![format!("{rest}**")]
            } else if root.join(rest).is_dir() {
                vec![format!("{rest}/**")]
            } else {
                expand_git_glob_variants(rest)
            };
            for normalized in variants {
                rg_globs.push(format!("!{normalized}"));
                glob_rules.push(GlobRule::from(format!("!{normalized}")));
            }
            continue;
        }

        let clean = p.trim_start_matches("./");
        if clean.is_empty() {
            continue;
        }
        let has_glob_meta = clean.contains(['*', '?', '[', '{']);
        if has_glob_meta {
            has_positive_glob = true;
            for normalized in expand_git_glob_variants(clean) {
                rg_globs.push(normalized.clone());
                glob_rules.push(GlobRule::from(normalized));
            }
        } else if clean.ends_with('/') {
            let trimmed = clean.trim_end_matches('/');
            if !trimmed.is_empty() {
                literal_positive_count += 1;
                if root.join(trimmed).exists() {
                    literal_existing_count += 1;
                }
                let pat = format!("{trimmed}/**");
                rg_globs.push(pat.clone());
                glob_rules.push(GlobRule::from(pat));
            }
        } else {
            literal_positive_count += 1;
            let full = root.join(clean);
            if full.exists() {
                literal_existing_count += 1;
            }
            if full.is_dir() {
                let pat = format!("{clean}/**");
                rg_globs.push(pat.clone());
                glob_rules.push(GlobRule::from(pat));
            } else {
                rg_globs.push(clean.to_owned());
                glob_rules.push(GlobRule::from(clean.to_owned()));
                // If the path does not exist on disk yet, also allow directory form in glob rules.
                if !full.exists() {
                    let pat = format!("{clean}/**");
                    rg_globs.push(pat.clone());
                    glob_rules.push(GlobRule::from(pat));
                }
            }
        }
    }

    let all_literal_paths_missing =
        !has_positive_glob && literal_positive_count > 0 && literal_existing_count == 0;

    TranslatedPatterns {
        rg_globs,
        glob_rules,
        all_literal_paths_missing,
    }
}

/// Extracts a clean symbol identifier from literal queries such as `Divide(`, `func Divide`,
/// `class Foo`, or `Task::ulid`. Returns `None` for regexes or multi-word prose.
pub(crate) fn extract_candidate_symbol(query: &str, regex: bool) -> Option<String> {
    if regex {
        return None;
    }
    let mut s = query.trim();
    for prefix in [
        "pub async fn ",
        "pub fn ",
        "async fn ",
        "async def ",
        "export function ",
        "export class ",
        "export interface ",
        "export type ",
        "export const ",
        "func ",
        "function ",
        "def ",
        "fn ",
        "class ",
        "struct ",
        "interface ",
        "trait ",
        "enum ",
        "type ",
        "const ",
        "let ",
        "var ",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim_start();
            break;
        }
    }
    if let Some(rest) = s.strip_suffix("()") {
        s = rest;
    } else if let Some(rest) = s.strip_suffix('(') {
        s = rest;
    }
    if let Some(rest) = s.strip_prefix('.') {
        s = rest;
    }
    let s = s.trim();
    if s.len() < MIN_SYMBOL_ENRICH_LEN || s.len() > 120 {
        return None;
    }
    let mut chars = s.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    if chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '.')) {
        Some(s.to_owned())
    } else {
        None
    }
}

/// Decides whether an indexed definition is high-signal enough to prepend as a header.
/// Prevents generic lowercase field/variable names (e.g. `taskId` -> `CheckpointTracker::taskId`)
/// from being promoted when the symbol appears across many files.
fn is_high_signal_definition(
    matched: &DefinitionMatch,
    sym_query: &str,
    rg_file_count: usize,
) -> bool {
    let is_qualified = sym_query.contains("::") || sym_query.contains('.');
    let is_all_caps_const = sym_query.len() >= MIN_SYMBOL_ENRICH_LEN
        && sym_query
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    match matched.symbol_kind.as_deref() {
        Some("function" | "class" | "interface" | "enum" | "alias" | "module") => true,
        Some("value") => is_qualified || is_all_caps_const || rg_file_count <= 5,
        _ => is_qualified || rg_file_count <= 15,
    }
}

/// Filters close symbol suggestions in Stage 3b so short generic names (e.g. `add`, `run`, `task`)
/// do not pollute negative existence checks for longer compound symbols.
fn is_close_symbol_suggestion(query: &str, candidate_name: &str) -> bool {
    let q_bare = query
        .rsplit_once("::")
        .or_else(|| query.rsplit_once('.'))
        .map_or(query, |(_, bare)| bare)
        .to_lowercase();
    let c_bare = candidate_name
        .rsplit_once("::")
        .or_else(|| candidate_name.rsplit_once('.'))
        .map_or(candidate_name, |(_, bare)| bare)
        .to_lowercase();
    if c_bare.is_empty() || q_bare.is_empty() {
        return false;
    }
    if c_bare == q_bare || c_bare.contains(&q_bare) {
        return true;
    }
    let c_len = c_bare.chars().count();
    let q_len = q_bare.chars().count();
    c_len >= 5 && c_len * 2 >= q_len && q_bare.contains(&c_bare)
}

pub(crate) async fn execute(
    engine: &Arc<ZvecGrep>,
    index_ops: &Arc<dyn IndexOperationProvider>,
    input: CodeSearchInput,
    context: RequestContext<RoleServer>,
) -> Result<CallToolResult, ErrorData> {
    let root = PathBuf::from(input.root.trim());
    if !root.is_absolute() {
        return Err(ErrorData::invalid_params(
            "root must be an absolute path",
            None,
        ));
    }
    let query = input.query.trim().to_owned();
    if query.is_empty() {
        return Err(ErrorData::invalid_params("query must not be empty", None));
    }

    let max_matches = input
        .max_matches
        .unwrap_or(DEFAULT_MAX_MATCHES)
        .clamp(1, HARD_MAX_MATCHES);
    let translated = translate_file_patterns(&root, &input.file_patterns);
    let prioritize_prod = !globs_target_non_production(&translated.glob_rules);
    let candidate_symbol = extract_candidate_symbol(&query, input.regex);

    // Stage 1: Native Rust ripgrep search (wide candidate pool, unified OR globs).
    // If regex parsing fails on PCRE2-style unescaped `{` or literal `foo(`, auto-recover
    // rather than wasting a review turn on a syntax error.
    let mut effective_regex = input.regex;
    let mut regex_fallback_note: Option<&'static str> = None;
    let rg_res = run_rg(
        engine,
        &context,
        &root,
        &query,
        input.case_sensitive,
        input.regex,
        translated.rg_globs.clone(),
        MAX_RG_CANDIDATES,
    )
    .await;

    let rg_reply = match rg_res {
        Ok(reply) => reply,
        Err(error) => {
            if input.regex && error.to_string().to_lowercase().contains("regex") {
                let mut recovered = None;
                if let Some(fixed) = escape_lone_braces(&query)
                    && let Ok(reply) = run_rg(
                        engine,
                        &context,
                        &root,
                        &fixed,
                        input.case_sensitive,
                        true,
                        translated.rg_globs.clone(),
                        MAX_RG_CANDIDATES,
                    )
                    .await
                {
                    recovered = Some(reply);
                }
                if recovered.is_none() && query.contains('|') {
                    let alt = literal_alternation_regex(&query);
                    if !alt.is_empty()
                        && let Ok(reply) = run_rg(
                            engine,
                            &context,
                            &root,
                            &alt,
                            input.case_sensitive,
                            true,
                            translated.rg_globs.clone(),
                            MAX_RG_CANDIDATES,
                        )
                        .await
                    {
                        regex_fallback_note =
                            Some("[Note: invalid regex pattern; retried alternation branches literally]\n");
                        recovered = Some(reply);
                    }
                }
                if recovered.is_none()
                    && !query.contains('|')
                    && let Ok(reply) = run_rg(
                        engine,
                        &context,
                        &root,
                        &query,
                        input.case_sensitive,
                        false,
                        translated.rg_globs.clone(),
                        MAX_RG_CANDIDATES,
                    )
                    .await
                {
                    effective_regex = false;
                    regex_fallback_note =
                        Some("[Note: invalid regex pattern; retried as literal text]\n");
                    recovered = Some(reply);
                }
                if let Some(reply) = recovered {
                    reply
                } else {
                    return Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                        "Error: invalid regular expression '{query}': {error}; escape literal '(' as '\\(' or set use_perl_regexp=false to search literally."
                    ))]));
                }
            } else {
                return Ok(error_result(&error));
            }
        }
    };

    let rg_file_count = rg_reply
        .items
        .iter()
        .map(|i| &i.relative_path)
        .collect::<HashSet<_>>()
        .len();

    // Stage 2: Exact indexed definition + compact resolved production callers header.
    // Request up to 12 candidates so test/mock definitions do not mask 1-2 production definitions.
    let mut header = String::new();
    let mut def_suggestions = Vec::new();
    let mut boosted_files: HashSet<PathBuf> = HashSet::new();
    if let Some(ref sym) = candidate_symbol {
        let def_req = DefinitionOptions {
            root: Some(root.clone()),
            symbol: sym.clone(),
            globs: translated.glob_rules.clone(),
            limit: Some(12),
            preview: DefinitionPreview::Short,
            ..DefinitionOptions::default()
        };
        let def_res = request::run(&context, |_, signal| {
            let mut req = def_req.clone();
            req.signal = Some(signal);
            let eng = Arc::clone(engine);
            let ops = Arc::clone(index_ops);
            async move { ops.find_definition(&eng, req).await }
        })
        .await;

        if let Ok(def_result) = def_res {
            let prod_matches: Vec<_> = def_result
                .matches
                .iter()
                .filter(|m| !prioritize_prod || symbol_path_priority(&m.symbol.file_path) == 0)
                .filter(|m| is_high_signal_definition(m, sym, rg_file_count))
                .collect();
            if !prod_matches.is_empty() && prod_matches.len() <= 2 {
                for m in &prod_matches {
                    boosted_files.insert(m.symbol.file_path.clone());
                }
                format_definition_header(&mut header, &prod_matches);
                if input.include_graph {
                    let is_graph_target = prod_matches.iter().any(|m| {
                        matches!(
                            m.symbol_kind.as_deref(),
                            Some("function" | "class" | "interface" | "enum")
                        )
                    });
                    if is_graph_target {
                        // Query all incoming edge kinds (Calls including class constructors,
                        // Implements/Extends, Imports, Declares) so OOP types and C++/Java
                        // declarations do not lose high-signal graph context.
                        let rel_req = RelationshipOptions {
                            root: Some(root.clone()),
                            symbol: sym.clone(),
                            globs: translated.glob_rules.clone(),
                            kinds: None,
                            limit: Some(CALLER_CANDIDATE_LIMIT),
                            ..RelationshipOptions::default()
                        };
                        let rel_res = request::run(&context, |_, signal| {
                            let mut req = rel_req.clone();
                            req.signal = Some(signal);
                            let eng = Arc::clone(engine);
                            let ops = Arc::clone(index_ops);
                            async move { ops.relationships(&eng, Direction::In, req).await }
                        })
                        .await;
                        if let Ok(rel_result) = rel_res {
                            format_relationships_header(
                                &mut header,
                                &rel_result,
                                prioritize_prod,
                                &mut boosted_files,
                            );
                        }
                    }
                }
            } else if def_result.matches.is_empty() {
                def_suggestions = def_result.suggestions;
            }
        }
    }

    // If Stage 1 found exact matches, rank production/def/exact-case first and annotate
    // displayed matches with their AST enclosing symbols from the index.
    if !rg_reply.items.is_empty() {
        let mut out = String::new();
        if let Some(note) = regex_fallback_note {
            out.push_str(note);
        }
        if !header.is_empty() {
            out.push_str(&header);
            out.push('\n');
        }
        let body_budget = MAX_OUTPUT_BYTES.saturating_sub(out.len()).max(4_000);
        format_rg_matches_enriched(
            engine,
            &context,
            &root,
            &mut out,
            &query,
            input.case_sensitive,
            effective_regex,
            &rg_reply,
            prioritize_prod,
            &boosted_files,
            max_matches,
            body_budget,
        )
        .await;
        return Ok(CallToolResult::success(vec![ContentBlock::text(out)]));
    }

    // Stage 3: Precision-preserving zero-match rescue.
    // 3a. Path-relaxation ONLY when every explicit file_pattern path does not exist on disk
    // (rescues guessed wrong directory paths like `src/config.h.cmake` or `shell/BUILD.gn`,
    // without polluting negative checks against real existing files).
    if translated.all_literal_paths_missing {
        let mut rescue = String::new();
        if let Some(ref sym) = candidate_symbol {
            let wide_def_req = DefinitionOptions {
                root: Some(root.clone()),
                symbol: sym.clone(),
                globs: Vec::new(),
                limit: Some(6),
                preview: DefinitionPreview::Short,
                ..DefinitionOptions::default()
            };
            if let Ok(wide_def) = request::run(&context, |_, signal| {
                let mut req = wide_def_req.clone();
                req.signal = Some(signal);
                let eng = Arc::clone(engine);
                let ops = Arc::clone(index_ops);
                async move { ops.find_definition(&eng, req).await }
            })
            .await
                && !wide_def.matches.is_empty()
            {
                let prod: Vec<_> = wide_def
                    .matches
                    .iter()
                    .filter(|m| symbol_path_priority(&m.symbol.file_path) == 0)
                    .take(2)
                    .collect();
                let chosen = if prod.is_empty() {
                    wide_def.matches.iter().take(2).collect()
                } else {
                    prod
                };
                rescue.push_str(
                    "[Specified file_patterns path(s) do not exist; found indexed definition elsewhere]\n",
                );
                format_definition_header(&mut rescue, &chosen);
                return Ok(CallToolResult::success(vec![ContentBlock::text(rescue)]));
            }
        }
        if let Ok(wide_rg) = run_rg(
            engine,
            &context,
            &root,
            &query,
            input.case_sensitive,
            input.regex,
            Vec::new(),
            80,
        )
        .await
            && !wide_rg.items.is_empty()
        {
            rescue.push_str(
                "[Specified file_patterns path(s) do not exist; top workspace matches (production prioritized)]\n",
            );
            format_rg_matches_enriched(
                engine,
                &context,
                &root,
                &mut rescue,
                &query,
                input.case_sensitive,
                input.regex,
                &wide_rg,
                true,
                &HashSet::new(),
                25,
                5_000,
            )
            .await;
            return Ok(CallToolResult::success(vec![ContentBlock::text(rescue)]));
        }
    }

    // 3b. When searching workspace-wide for a specific identifier and exact text missed,
    // surface only strict close symbol suggestions (no noisy blind semantic chunk dump).
    if input.file_patterns.is_empty()
        && !input.regex
        && let Some(ref sym) = candidate_symbol
    {
        let close: Vec<_> = def_suggestions
            .iter()
            .filter(|s| is_close_symbol_suggestion(sym, &s.name))
            .take(5)
            .collect();
        if !close.is_empty() {
            let mut rescue =
                String::from("No exact text matches.\n[Closest indexed symbol definitions]:\n");
            for sym in close {
                rescue.push_str(&format!(
                    "  {}  {}:{}\n",
                    sym.name,
                    sym.file_path.display(),
                    sym.start_line
                ));
            }
            return Ok(CallToolResult::success(vec![ContentBlock::text(rescue)]));
        }
    }

    let mode = if input.regex {
        "regex (use_perl_regexp: true)"
    } else {
        "literal. If you intended a regex search, set use_perl_regexp: true"
    };
    Ok(CallToolResult::success(vec![ContentBlock::text(format!(
        "No matches found\nSearch mode: {mode}."
    ))]))
}

#[allow(clippy::too_many_arguments)]
async fn run_rg(
    engine: &Arc<ZvecGrep>,
    context: &RequestContext<RoleServer>,
    root: &Path,
    query: &str,
    case_sensitive: bool,
    regex: bool,
    mut globs: Vec<String>,
    limit: usize,
) -> Result<ContextResult, zg_engine::EngineError> {
    let mut rg_options = RgOptions::default();
    rg_options.fixed_strings = !regex;
    rg_options.ignore_case = !case_sensitive;
    rg_options.max_count = Some(if globs.is_empty() { 30 } else { 60 });

    // Include tracked dotfiles/dotdirs (e.g. `.github/workflows/`, `.gitignore`, `.ruff.toml`)
    // just like `git grep`, while always skipping VCS and index internals.
    globs.push("!.git/**".to_owned());
    globs.push("!.zvec-grep/**".to_owned());

    let mut req = ContextOptions {
        root: Some(root.to_path_buf()),
        query: Some(query.to_owned()),
        rg: true,
        rg_options,
        hidden: true,
        globs,
        limit: Some(limit),
        ..ContextOptions::default()
    };
    request::run(context, |progress, signal| {
        req.on_progress = progress;
        req.signal = Some(signal);
        let eng = Arc::clone(engine);
        async move { eng.context(req).await }
    })
    .await
}

fn format_definition_header(out: &mut String, selected: &[&DefinitionMatch]) {
    if selected.is_empty() {
        return;
    }
    out.push_str("[Indexed Definition]\n");
    for (idx, item) in selected.iter().enumerate() {
        let sym = &item.symbol;
        let loc = if sym.end_line > sym.start_line {
            format!(
                "{}:{}-{}",
                sym.file_path.display(),
                sym.start_line,
                sym.end_line
            )
        } else {
            format!("{}:{}", sym.file_path.display(), sym.start_line)
        };
        let decl = if item.declaration {
            " (declaration)"
        } else {
            ""
        };
        out.push_str(&format!("  {}  {}{}\n", sym.name, loc, decl));
        if idx == 0 {
            if let Some(DefinitionSource::Complete(text) | DefinitionSource::Truncated(text)) =
                &item.source
            {
                let mut ln = sym.start_line;
                for line in text.lines().take(MAX_DEF_SNIPPET_LINES) {
                    if out.len() > MAX_DEF_HEADER_BYTES {
                        out.push_str("    ...\n");
                        break;
                    }
                    let clean_line = sanitize_line(line);
                    out.push_str(&format!("    {ln} | {clean_line}\n"));
                    ln += 1;
                }
            } else if let Some(sig) = &item.signature {
                out.push_str(&format!("    {}\n", sanitize_line(sig)));
            }
        } else if let Some(sig) = &item.signature {
            out.push_str(&format!("    {}\n", sanitize_line(sig)));
        }
    }
}

fn edge_kind_label(kind: GraphEdgeKind) -> &'static str {
    match kind {
        GraphEdgeKind::Calls => "",
        GraphEdgeKind::Implements => " [implements]",
        GraphEdgeKind::Extends => " [extends]",
        GraphEdgeKind::Imports => " [imports]",
        GraphEdgeKind::Declares => " [declares]",
        GraphEdgeKind::Contains => " [contains]",
    }
}

fn format_relationships_header(
    out: &mut String,
    result: &zg_engine::api::relationships::RelationshipResult,
    prioritize_prod: bool,
    boosted_files: &mut HashSet<PathBuf>,
) {
    // Tier incoming edges so primary behavioral edges (Calls / Implements / Extends) rank
    // ahead of structural edges (Imports / Declares / Contains) and named symbols rank ahead
    // of file-level sites, without dropping secondary edges when primary ones are absent.
    let mut primary_named: Vec<(GraphEdgeKind, PathBuf, String)> = Vec::new();
    let mut secondary_named: Vec<(GraphEdgeKind, PathBuf, String)> = Vec::new();
    let mut file_level: Vec<(GraphEdgeKind, PathBuf, String)> = Vec::new();
    let mut seen_named: HashSet<(String, PathBuf, GraphEdgeKind)> = HashSet::new();
    let mut seen_file_level: HashSet<(PathBuf, GraphEdgeKind)> = HashSet::new();

    for matched in result.matches.iter().take(2) {
        for edge in &matched.edges {
            if prioritize_prod && symbol_path_priority(&edge.file_path) > 1 {
                continue;
            }
            let is_named = edge.symbol.is_some();
            let caller_name = edge
                .symbol
                .as_ref()
                .map_or("(file-level)", |s| s.name.as_str());
            if is_named {
                if !seen_named.insert((caller_name.to_owned(), edge.file_path.clone(), edge.kind)) {
                    continue;
                }
            } else if !seen_file_level.insert((edge.file_path.clone(), edge.kind)) {
                continue;
            }
            let loc = match edge.line {
                Some(line) => format!("{}:{}", edge.file_path.display(), line),
                None => edge.file_path.display().to_string(),
            };
            let kind_tag = edge_kind_label(edge.kind);
            let mut entry = format!("  {caller_name}{kind_tag}  {loc}\n");
            if let Some(snippet) = &edge.snippet {
                let target_prefix = edge.line.map(|l| format!("{l} | "));
                let chosen = target_prefix
                    .as_deref()
                    .and_then(|pfx| snippet.lines().find(|l| l.starts_with(pfx)))
                    .or_else(|| snippet.lines().next());
                if let Some(line) = chosen {
                    entry.push_str(&format!("    {}\n", sanitize_line(line)));
                }
            }
            let item = (edge.kind, edge.file_path.clone(), entry);
            if !is_named {
                file_level.push(item);
            } else if matches!(
                edge.kind,
                GraphEdgeKind::Calls | GraphEdgeKind::Implements | GraphEdgeKind::Extends
            ) {
                primary_named.push(item);
            } else {
                secondary_named.push(item);
            }
            if primary_named.len() >= MAX_CALLERS_IN_HEADER {
                break;
            }
        }
        if primary_named.len() >= MAX_CALLERS_IN_HEADER {
            break;
        }
    }

    let chosen: Vec<(GraphEdgeKind, PathBuf, String)> = primary_named
        .into_iter()
        .chain(secondary_named)
        .chain(file_level)
        .take(MAX_CALLERS_IN_HEADER)
        .collect();
    if !chosen.is_empty() {
        let all_calls = chosen.iter().all(|(k, _, _)| *k == GraphEdgeKind::Calls);
        let title = if all_calls {
            "[Resolved Production Callers (call graph)]"
        } else {
            "[Resolved Production Callers / References (graph)]"
        };
        out.push_str(title);
        out.push('\n');
        for (_, fp, line) in chosen {
            boosted_files.insert(fp);
            out.push_str(&line);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn format_rg_matches_enriched(
    engine: &Arc<ZvecGrep>,
    context: &RequestContext<RoleServer>,
    root: &Path,
    out: &mut String,
    query: &str,
    case_sensitive: bool,
    regex: bool,
    reply: &ContextResult,
    prioritize_prod: bool,
    boosted_files: &HashSet<PathBuf>,
    max_matches: usize,
    max_bytes: usize,
) {
    let sensitivity = if case_sensitive {
        "case-sensitive"
    } else {
        "case-insensitive"
    };
    out.push_str(&format!("Search results for '{query}' ({sensitivity}):\n"));

    let mut by_file: BTreeMap<PathBuf, Vec<(Option<usize>, String)>> = BTreeMap::new();
    let total_items = reply.items.len();
    for item in &reply.items {
        let line_no = match &item.content_range {
            ContentRange::Text { start_line, .. } => Some(*start_line),
            _ => None,
        };
        by_file
            .entry(item.relative_path.clone())
            .or_default()
            .push((line_no, item.content.clone()));
    }

    // Rank files: production priority first, then definition/caller files, then exact-case literal matches.
    let mut ordered: Vec<(PathBuf, Vec<(Option<usize>, String)>)> = by_file.into_iter().collect();
    ordered.sort_by(|(pa, rows_a), (pb, rows_b)| {
        let prio_a = if prioritize_prod {
            symbol_path_priority(pa)
        } else {
            0
        };
        let prio_b = if prioritize_prod {
            symbol_path_priority(pb)
        } else {
            0
        };
        let boost_a = !boosted_files.contains(pa);
        let boost_b = !boosted_files.contains(pb);
        let exact_a = if !case_sensitive && !regex {
            !rows_a.iter().any(|(_, text)| text.contains(query))
        } else {
            false
        };
        let exact_b = if !case_sensitive && !regex {
            !rows_b.iter().any(|(_, text)| text.contains(query))
        } else {
            false
        };
        (prio_a, boost_a, exact_a, pa).cmp(&(prio_b, boost_b, exact_b, pb))
    });

    let total_files = ordered.len();
    // Adaptive per-file cap prevents dropping matches in focused 1-3 file searches
    // while keeping broad workspace-wide searches balanced across files without aggressive recall loss.
    let (effective_max_matches, per_file_cap, effective_max_bytes) = if total_files <= 3 {
        (max_matches, max_matches, max_bytes)
    } else if total_files <= 10 {
        (max_matches, 25, max_bytes)
    } else {
        (max_matches, 12, max_bytes)
    };

    // Pass 1: Select the exact rows that fit within match and byte budgets.
    let mut selected: Vec<(PathBuf, Vec<(Option<usize>, String)>)> = Vec::new();
    let mut planned_matches = 0usize;
    let mut planned_bytes = 0usize;
    let mut truncated = false;

    for (path, rows) in ordered {
        if planned_matches >= effective_max_matches || planned_bytes >= effective_max_bytes {
            truncated = true;
            break;
        }
        let header_est = path.as_os_str().len() + 12;
        if planned_bytes + header_est > effective_max_bytes && planned_matches > 0 {
            truncated = true;
            break;
        }
        planned_bytes += header_est;
        let mut chosen_rows = Vec::new();
        for (line_no, content) in rows {
            if planned_matches >= effective_max_matches
                || chosen_rows.len() >= per_file_cap
                || planned_bytes >= effective_max_bytes
            {
                truncated = true;
                break;
            }
            let clean = sanitize_line(&content);
            let row_est = clean.len() + 14;
            if planned_bytes + row_est > effective_max_bytes && planned_matches > 0 {
                truncated = true;
                break;
            }
            planned_bytes += row_est;
            planned_matches += 1;
            chosen_rows.push((line_no, clean));
        }
        if !chosen_rows.is_empty() {
            selected.push((path, chosen_rows));
        }
    }

    // Pass 2: Look up AST enclosing symbols only for displayed files (fast indexed DB read).
    let lookup_input: Vec<(PathBuf, Vec<usize>)> = selected
        .iter()
        .take(MAX_ENCLOSING_LOOKUP_FILES)
        .map(|(path, rows)| {
            let lines = rows.iter().filter_map(|(ln, _)| *ln).collect::<Vec<_>>();
            (path.clone(), lines)
        })
        .filter(|(_, lines)| !lines.is_empty())
        .collect();

    let enclosing: HashMap<(PathBuf, usize), String> = if lookup_input.is_empty() {
        HashMap::new()
    } else {
        let root_buf = root.to_path_buf();
        request::run(context, |_, signal| {
            let eng = Arc::clone(engine);
            let req_lines = lookup_input.clone();
            let root_clone = root_buf.clone();
            async move { eng.enclosing_symbols(Some(root_clone), req_lines, Some(signal)).await }
        })
        .await
        .unwrap_or_default()
    };

    // Pass 3: Render with compact `[in Scope::func]` subheaders whenever enclosing symbol changes.
    // Reset `last_sym` whenever a line has no enclosing symbol (e.g. a new declaration header) so
    // subsequent declarations are never visually mis-grouped under the previous function.
    let mut shown_matches = 0usize;
    for (path, rows) in selected {
        out.push_str(&format!("\nFile: {}\n", path.display()));
        let mut last_sym: Option<&str> = None;
        for (line_no, clean) in rows {
            match line_no.and_then(|ln| enclosing.get(&(path.clone(), ln))) {
                Some(sym) => {
                    if last_sym != Some(sym.as_str()) {
                        out.push_str(&format!("[in {sym}]\n"));
                        last_sym = Some(sym.as_str());
                    }
                }
                None => {
                    last_sym = None;
                }
            }
            match line_no {
                Some(ln) => out.push_str(&format!("{ln}|{clean}\n")),
                None => out.push_str(&format!("{clean}\n")),
            }
            shown_matches += 1;
        }
    }

    if truncated || total_items > shown_matches {
        out.push_str(&format!(
            "\n[Showing {shown_matches} of {total_items}+ matches across {total_files} files (production files prioritized); narrow file_patterns or query for more.]\n"
        ));
    }
}

fn sanitize_line(raw: &str) -> String {
    let trimmed = raw.trim_end();
    let mut out = String::new();
    let mut count = 0usize;
    for ch in trimmed.chars() {
        if count >= MAX_LINE_CHARS {
            out.push('…');
            break;
        }
        out.push(if ch.is_control() && ch != '\t' { ' ' } else { ch });
        count += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use zg_engine::api::symbols::SymbolDefinition;

    #[test]
    fn extracts_candidate_symbols_from_common_queries() {
        assert_eq!(
            extract_candidate_symbol("Divide(", false).as_deref(),
            Some("Divide")
        );
        assert_eq!(
            extract_candidate_symbol("func Compute", false).as_deref(),
            Some("Compute")
        );
        assert_eq!(
            extract_candidate_symbol("Task::ulid", false).as_deref(),
            Some("Task::ulid")
        );
        assert_eq!(
            extract_candidate_symbol(".setUlid(", false).as_deref(),
            Some("setUlid")
        );
        assert_eq!(extract_candidate_symbol("foo|bar", true), None);
        assert_eq!(extract_candidate_symbol("foo|bar", false), None);
        assert_eq!(extract_candidate_symbol("two words here", false), None);
        assert_eq!(extract_candidate_symbol("key", false), None);
    }

    #[test]
    fn translates_mixed_globs_and_git_dir_wildcards() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("CMakeLists.txt"), "").expect("write file");
        std::fs::create_dir_all(dir.path().join("src/pkg")).expect("mkdir");

        let translated = translate_file_patterns(
            dir.path(),
            &[
                "*.cmake".into(),
                "CMakeLists.txt".into(),
                "*/config.h.in".into(),
                "src/*/foo.h".into(),
                "pkg/sub/*.java".into(),
                ":(exclude)*_test.go".into(),
                "src/pkg/".into(),
                ":!vendor/".into(),
            ],
        );
        assert_eq!(
            translated.rg_globs,
            vec![
                "*.cmake",
                "CMakeLists.txt",
                "**/config.h.in",
                "src/**/foo.h",
                "pkg/sub/*.java",
                "pkg/sub/**/*.java",
                "!*_test.go",
                "src/pkg/**",
                "!vendor/**"
            ]
        );
        assert!(!translated.all_literal_paths_missing);

        let missing =
            translate_file_patterns(dir.path(), &["src/nonexistent/foo.cpp".into()]);
        assert!(missing.all_literal_paths_missing);
    }

    #[test]
    fn recovers_pcre_lone_braces_and_literal_alternations() {
        assert_eq!(
            escape_lone_braces("nats.NewNatsStore|nats.Client{|NewNATS").as_deref(),
            Some("nats.NewNatsStore|nats.Client\\{|NewNATS")
        );
        assert_eq!(escape_lone_braces("foo{1,3}|bar{2}"), None);
        assert_eq!(
            literal_alternation_regex("model.Forward(|.Forward(next"),
            "model\\.Forward\\(|\\.Forward\\(next"
        );
    }

    #[test]
    fn guards_definition_header_against_generic_values() {
        let field = DefinitionMatch {
            symbol: SymbolDefinition {
                name: "CheckpointTracker::taskId".into(),
                file_path: PathBuf::from("src/CheckpointTracker.ts"),
                start_line: 42,
                end_line: 42,
            },
            symbol_kind: Some("value".into()),
            declaration: false,
            signature: None,
            source: None,
        };
        assert!(!is_high_signal_definition(&field, "taskId", 30));
        assert!(is_high_signal_definition(&field, "CheckpointTracker::taskId", 30));
        assert!(is_high_signal_definition(&field, "taskId", 3));

        let all_caps = DefinitionMatch {
            symbol_kind: Some("value".into()),
            ..field.clone()
        };
        assert!(is_high_signal_definition(&all_caps, "REACT_ACTIVITY_TYPE", 25));

        let func = DefinitionMatch {
            symbol_kind: Some("function".into()),
            ..field
        };
        assert!(is_high_signal_definition(&func, "buildApiHandler", 25));
    }

    #[test]
    fn formats_all_incoming_edge_kinds_with_priority_and_labels() {
        use zg_engine::api::relationships::{
            RelationshipEdge, RelationshipResult, SymbolRelationships,
        };
        let make_edge = |kind: GraphEdgeKind, name: Option<&str>, file: &str, line: usize| {
            RelationshipEdge {
                kind,
                direction: Direction::In,
                file_path: PathBuf::from(file),
                symbol: name.map(|n| SymbolDefinition {
                    name: n.into(),
                    file_path: PathBuf::from(file),
                    start_line: line,
                    end_line: line,
                }),
                line: Some(line),
                column: None,
                snippet: None,
            }
        };
        let result = RelationshipResult {
            matches: vec![SymbolRelationships {
                symbol: SymbolDefinition {
                    name: "TableExpressionModifiers".into(),
                    file_path: PathBuf::from("src/Table.h"),
                    start_line: 10,
                    end_line: 20,
                },
                truncated: false,
                edges: vec![
                    make_edge(GraphEdgeKind::Imports, None, "src/imp.cpp", 1),
                    make_edge(GraphEdgeKind::Declares, Some("DB::Table"), "src/Table.h", 10),
                    make_edge(GraphEdgeKind::Calls, Some("buildJoinTree"), "src/Join.cpp", 87),
                    make_edge(GraphEdgeKind::Calls, Some("buildJoinTree"), "src/Join.cpp", 99),
                    make_edge(GraphEdgeKind::Implements, Some("CustomMod"), "src/Custom.cpp", 5),
                ],
                possible_call_sites: vec![],
            }],
            suggestions: vec![],
        };
        let mut out = String::new();
        let mut boosted = HashSet::new();
        format_relationships_header(&mut out, &result, true, &mut boosted);
        assert!(out.starts_with("[Resolved Production Callers / References (graph)]\n"));
        // Primary behavioral edges rank ahead of Declares and file-level Imports.
        let pos_call = out.find("buildJoinTree  src/Join.cpp:87").unwrap();
        let pos_impl = out.find("CustomMod [implements]  src/Custom.cpp:5").unwrap();
        let pos_decl = out.find("DB::Table [declares]  src/Table.h:10").unwrap();
        let pos_imp = out.find("(file-level) [imports]  src/imp.cpp:1").unwrap();
        assert!(pos_call < pos_decl && pos_impl < pos_decl && pos_decl < pos_imp);
        // Duplicate call site in the same function/file is deduplicated.
        assert!(!out.contains("src/Join.cpp:99"));
        assert!(boosted.contains(&PathBuf::from("src/Join.cpp")));
        assert!(boosted.contains(&PathBuf::from("src/Table.h")));
    }
}
