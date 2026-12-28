//! Structured, bounded, production-prioritized code search combining indexed hybrid
//! recall (FTS + Vector with RRF fusion and code-rule ranking), indexed symbol definitions,
//! resolved call-graph callers, AST enclosing-symbol labels, and precision-guarded
//! approximate recall (with native ripgrep reserved for complex regexes and unindexed files).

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
            options::{QueryFilter, RefreshPolicy, RgOptions, SymbolType},
            result::{ContentRange, ContextItem, EntityMetadata, MatchedBy},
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
const HYBRID_RECALL_LIMIT: usize = 60;
const SPARSE_EXACT_GAPFILL_MAX_FILES: usize = 8;
const GAPFILL_RG_LIMIT: usize = 120;
const GAPFILL_BROAD_FILE_THRESHOLD: usize = 20;
const MAX_OUTPUT_BYTES: usize = 14_000;
const MAX_DEF_SNIPPET_LINES: usize = 14;
const MAX_DEF_HEADER_BYTES: usize = 1_600;
const MAX_CALLERS_IN_HEADER: usize = 5;
const CALLER_CANDIDATE_LIMIT: usize = 25;
const MAX_LINE_CHARS: usize = 260;
const MIN_SYMBOL_ENRICH_LEN: usize = 5;
const MAX_ENCLOSING_LOOKUP_FILES: usize = 30;
const RELATED_SUPPLEMENT_MAX_EXACT_FILES: usize = 4;
const RELATED_SUPPLEMENT_MAX_HITS: usize = 3;
const RELATED_SUPPLEMENT_MAX_LINES: usize = 6;
const RELATED_SUPPLEMENT_MAX_BYTES: usize = 2_200;
const APPROX_RESCUE_MAX_HITS: usize = 5;
const APPROX_RESCUE_MAX_LINES: usize = 10;
const APPROX_RESCUE_MAX_BYTES: usize = 4_800;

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
    /// True when all positive file_patterns are explicit file paths and at least one exists on disk.
    pub(crate) has_explicit_file_targets: bool,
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

/// Returns true when a regex-mode query actually uses regular-expression syntax that cannot be
/// evaluated faithfully by indexed FTS + Vector recall.
fn needs_regex_engine(query: &str, regex: bool) -> bool {
    if !regex {
        return false;
    }
    !query
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | ' ' | '-' | '/'))
}

/// Translates git-style pathspecs and globs into unified ripgrep globs (OR-unioned across positive rules)
/// and engine `GlobRule`s. Using globs for all entries avoids ripgrep's intersection between positional
/// paths and `-g` globs as well as hard errors when one of several candidate file paths does not exist.
pub(crate) fn translate_file_patterns(root: &Path, patterns: &[String]) -> TranslatedPatterns {
    let mut rg_globs = Vec::new();
    let mut glob_rules = Vec::new();
    let mut literal_positive_count = 0usize;
    let mut literal_existing_count = 0usize;
    let mut literal_existing_file_count = 0usize;
    let mut has_positive_glob = false;
    let mut has_positive_dir = false;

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
                has_positive_dir = true;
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
                has_positive_dir = true;
                let pat = format!("{clean}/**");
                rg_globs.push(pat.clone());
                glob_rules.push(GlobRule::from(pat));
            } else {
                if full.is_file() {
                    literal_existing_file_count += 1;
                }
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
    let has_explicit_file_targets =
        !has_positive_glob && !has_positive_dir && literal_existing_file_count > 0;

    TranslatedPatterns {
        rg_globs,
        glob_rules,
        all_literal_paths_missing,
        has_explicit_file_targets,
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
    matched_file_count: usize,
) -> bool {
    let is_qualified = sym_query.contains("::") || sym_query.contains('.');
    let is_all_caps_const = sym_query.len() >= MIN_SYMBOL_ENRICH_LEN
        && sym_query
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    match matched.symbol_kind.as_deref() {
        Some("function" | "class" | "interface" | "enum" | "alias" | "module") => true,
        Some("value") => is_qualified || is_all_caps_const || matched_file_count <= 5,
        _ => is_qualified || matched_file_count <= 15,
    }
}

/// Filters close symbol suggestions so short generic names (e.g. `add`, `run`, `task`)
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

fn is_boilerplate_token(tok_lower: &str) -> bool {
    matches!(
        tok_lower,
        "void"
            | "const"
            | "bool"
            | "boolean"
            | "int"
            | "uint"
            | "size_t"
            | "auto"
            | "def"
            | "func"
            | "function"
            | "var"
            | "let"
            | "mut"
            | "pub"
            | "return"
            | "class"
            | "struct"
            | "enum"
            | "interface"
            | "trait"
            | "impl"
            | "type"
            | "public"
            | "private"
            | "protected"
            | "static"
            | "async"
            | "await"
            | "override"
            | "virtual"
            | "final"
            | "inline"
            | "extern"
            | "export"
            | "default"
            | "std"
            | "string"
            | "str"
            | "vec"
            | "new"
            | "self"
            | "this"
            | "true"
            | "false"
            | "null"
            | "none"
            | "nil"
            | "import"
            | "from"
            | "include"
            | "define"
            | "ifdef"
            | "ifndef"
            | "endif"
    )
}

struct QueryProfile {
    sig_tokens: Vec<String>,
    is_plain_single_ident: bool,
    is_natural_language: bool,
}

/// Analyzes a literal query into significant tokens and structural shape so approximate
/// FTS+Vector results can be precision-gated without breaking negative existence checks.
fn analyze_query(query: &str) -> QueryProfile {
    let trimmed = query.trim();
    let mut all_tokens: Vec<String> = Vec::new();
    let mut sig_tokens: Vec<String> = Vec::new();
    let mut seen_sig: HashSet<String> = HashSet::new();
    for raw in trimmed.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        if raw.len() < 3 || raw.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        all_tokens.push(raw.to_owned());
        let low = raw.to_ascii_lowercase();
        if !is_boilerplate_token(&low) && seen_sig.insert(low.clone()) {
            sig_tokens.push(low);
        }
        if all_tokens.len() >= 10 {
            break;
        }
    }
    let is_plain_single_ident = all_tokens.len() == 1
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_');
    let word_count = trimmed.split_whitespace().count();
    let has_code_punct = trimmed.contains("::")
        || trimmed.contains("->")
        || trimmed.contains('(')
        || trimmed.contains('<')
        || trimmed.contains('{')
        || trimmed.contains('=')
        || trimmed.contains('.');
    let is_natural_language = word_count >= 3 && !has_code_punct;
    QueryProfile {
        sig_tokens,
        is_plain_single_ident,
        is_natural_language,
    }
}

fn matched_by_tier(matched_by: MatchedBy) -> u8 {
    match matched_by {
        MatchedBy::FtsAndVector => 0,
        MatchedBy::Fts => 1,
        MatchedBy::Vector => 2,
        MatchedBy::Lexical => 3,
    }
}

fn matched_by_badge(matched_by: MatchedBy) -> &'static str {
    match matched_by {
        MatchedBy::FtsAndVector => "fts+vector",
        MatchedBy::Fts => "fts",
        MatchedBy::Vector => "vector",
        MatchedBy::Lexical => "lexical",
    }
}

fn item_symbol_label(item: &ContextItem) -> Option<(Option<&'static str>, String)> {
    match item.metadata.as_ref()? {
        EntityMetadata::Code(code) => {
            let name = code.symbol_name.as_deref()?;
            let qualified = match code.scope.as_deref().filter(|s| !s.is_empty()) {
                Some(scope) => format!("{scope}::{name}"),
                None => name.to_owned(),
            };
            let kind = code.symbol_type.map(|st| match st {
                SymbolType::Function => "function",
                SymbolType::Class => "class",
                SymbolType::Interface => "interface",
                SymbolType::Enum => "enum",
                SymbolType::Alias => "alias",
                SymbolType::Value => "value",
                SymbolType::Module => "module",
            });
            Some((kind, qualified))
        }
        EntityMetadata::Markdown(_) => None,
    }
}

fn item_line_span(item: &ContextItem) -> (usize, usize) {
    match &item.content_range {
        ContentRange::Text {
            start_line,
            end_line,
            ..
        } => (*start_line, (*end_line).max(*start_line)),
        _ => (1, 1),
    }
}

/// Checks whether a non-exact indexed FTS/Vector hit has sufficient relevance to surface
/// without polluting exact negative existence checks with loosely similar vector neighbors.
fn approx_hit_passes_guard(item: &ContextItem, profile: &QueryProfile) -> bool {
    let content_low = item.content.to_ascii_lowercase();
    let sym_name_low = match item.metadata.as_ref() {
        Some(EntityMetadata::Code(code)) => code
            .symbol_name
            .as_deref()
            .map(str::to_ascii_lowercase)
            .unwrap_or_default(),
        _ => String::new(),
    };
    let scope_low = match item.metadata.as_ref() {
        Some(EntityMetadata::Code(code)) => code
            .scope
            .as_deref()
            .map(str::to_ascii_lowercase)
            .unwrap_or_default(),
        _ => String::new(),
    };

    if profile.is_plain_single_ident {
        // Strict negative-check protection: only surface closely related symbol names.
        let tok = match profile.sig_tokens.first() {
            Some(t) if t.len() >= MIN_SYMBOL_ENRICH_LEN => t,
            _ => return false,
        };
        return !sym_name_low.is_empty() && is_close_symbol_suggestion(tok, &sym_name_low);
    }

    if profile.sig_tokens.is_empty() {
        return item.matched_by == MatchedBy::FtsAndVector && item.rank <= 5;
    }

    if profile.is_natural_language {
        if item.matched_by == MatchedBy::FtsAndVector {
            return true;
        }
        let matched_count = profile
            .sig_tokens
            .iter()
            .filter(|tok| {
                content_low.contains(tok.as_str())
                    || sym_name_low.contains(tok.as_str())
                    || scope_low.contains(tok.as_str())
            })
            .count();
        if item.matched_by == MatchedBy::Fts {
            return matched_count >= 2 || (profile.sig_tokens.len() == 1 && matched_count == 1);
        }
        // Pure vector hit on a natural-language query: allow top-ranked hits with at least
        // one topical token or high top-5 vector rank.
        return item.rank <= 5 || (item.rank <= 10 && matched_count >= 1);
    }

    // Code phrase, multi-word signature, or qualified expression.
    if profile.sig_tokens.len() >= 2 {
        let longest = profile
            .sig_tokens
            .iter()
            .max_by_key(|t| t.len())
            .map(String::as_str)
            .unwrap_or("");
        let matched_count = profile
            .sig_tokens
            .iter()
            .filter(|tok| {
                content_low.contains(tok.as_str())
                    || sym_name_low.contains(tok.as_str())
                    || scope_low.contains(tok.as_str())
            })
            .count();
        let longest_matched = content_low.contains(longest)
            || sym_name_low.contains(longest)
            || scope_low.contains(longest);
        if profile.sig_tokens.len() == 2 {
            if matched_count == 2 {
                return true;
            }
            return item.matched_by == MatchedBy::FtsAndVector && longest_matched && longest.len() >= 6;
        }
        return (matched_count >= 2 && longest_matched)
            || (item.matched_by == MatchedBy::FtsAndVector && longest_matched && matched_count >= 1);
    }

    // Single significant token with syntax wrapper (e.g. `class ItemBase`, `std::string toString`).
    let tok = &profile.sig_tokens[0];
    if tok.len() < MIN_SYMBOL_ENRICH_LEN {
        return false;
    }
    content_low.contains(tok.as_str()) || sym_name_low.contains(tok.as_str())
}

/// Checks whether a non-exact indexed hit is strong enough to append as a compact supplement
/// alongside sparse exact matches.
fn related_supplement_passes_guard(item: &ContextItem, profile: &QueryProfile) -> bool {
    match item.matched_by {
        MatchedBy::FtsAndVector => {
            if profile.is_plain_single_ident {
                let Some(tok) = profile.sig_tokens.first() else {
                    return false;
                };
                let content_low = item.content.to_ascii_lowercase();
                let sym_low = match item.metadata.as_ref() {
                    Some(EntityMetadata::Code(c)) => c
                        .symbol_name
                        .as_deref()
                        .map(str::to_ascii_lowercase)
                        .unwrap_or_default(),
                    _ => String::new(),
                };
                // Dual-route agreement where either the symbol is close or content shares the token.
                content_low.contains(tok.as_str())
                    || (!sym_low.is_empty() && is_close_symbol_suggestion(tok, &sym_low))
            } else {
                approx_hit_passes_guard(item, profile)
            }
        }
        MatchedBy::Fts => !profile.is_plain_single_ident && approx_hit_passes_guard(item, profile),
        MatchedBy::Vector | MatchedBy::Lexical => false,
    }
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

    // Real regex queries cannot be evaluated by FTS/Vector; handle them via ripgrep + post2 enrichment.
    if needs_regex_engine(&query, input.regex) {
        return execute_rg_path(
            engine,
            index_ops,
            &input,
            &context,
            &root,
            &query,
            &translated,
            prioritize_prod,
            max_matches,
        )
        .await;
    }

    let candidate_symbol = extract_candidate_symbol(&query, false);
    let profile = analyze_query(&query);

    // Stage 1: Indexed hybrid initial recall (FTS + Vector RRF fusion + zg code-rule ranking).
    let hybrid_res = run_hybrid_search(
        engine,
        index_ops,
        &context,
        &root,
        &query,
        &translated.glob_rules,
        candidate_symbol.is_some(),
        HYBRID_RECALL_LIMIT,
    )
    .await;

    let hybrid_reply = match hybrid_res {
        Ok(reply) if !reply.items.is_empty() || translated.all_literal_paths_missing => reply,
        // Fall back to ripgrep only when the index is unavailable or returned 0 items for an
        // existing unindexed target (e.g. hidden `.github/workflows/*.yml`).
        _ => {
            return execute_rg_path(
                engine,
                index_ops,
                &input,
                &context,
                &root,
                &query,
                &translated,
                prioritize_prod,
                max_matches,
            )
            .await;
        }
    };

    // Partition indexed recall items into exact line matches (Tier A) vs non-exact FTS/Vector
    // semantic/near matches (Tier B), while tracking every file's best FTS+Vector rank.
    let query_lower = query.to_ascii_lowercase();
    let mut exact_files: BTreeMap<PathBuf, ExactFileHits> = BTreeMap::new();
    let mut approx_items: Vec<&ContextItem> = Vec::new();
    let mut fts_files: HashSet<&Path> = HashSet::new();
    let mut hybrid_file_rank: HashMap<PathBuf, usize> = HashMap::new();

    for item in &hybrid_reply.items {
        hybrid_file_rank
            .entry(item.relative_path.clone())
            .and_modify(|r| *r = (*r).min(item.rank))
            .or_insert(item.rank);
        if matches!(item.matched_by, MatchedBy::Fts | MatchedBy::FtsAndVector) {
            fts_files.insert(item.relative_path.as_path());
        }
        let (start_line, end_line) = item_line_span(item);
        let span_len = end_line.saturating_sub(start_line);
        let sym_label = item_symbol_label(item).map(|(_, name)| name);

        let mut item_matched = false;
        for (offset, raw_line) in item.content.lines().enumerate() {
            let exact_case = raw_line.contains(&query);
            let matched = if input.case_sensitive {
                exact_case
            } else {
                exact_case || raw_line.to_ascii_lowercase().contains(&query_lower)
            };
            if matched {
                item_matched = true;
                let line_no = start_line + offset;
                let entry = exact_files
                    .entry(item.relative_path.clone())
                    .or_insert_with(|| ExactFileHits {
                        best_rank: item.rank,
                        has_exact_case: false,
                        lines: BTreeMap::new(),
                    });
                entry.best_rank = entry.best_rank.min(item.rank);
                entry.has_exact_case |= exact_case;
                let candidate_sym = sym_label.as_ref().map(|s| (span_len, s.clone()));
                entry
                    .lines
                    .entry(line_no)
                    .and_modify(|existing| {
                        // Prefer the tightest enclosing entity's AST symbol label when nested
                        // entities cover the same line.
                        if let Some((new_span, ref new_name)) = candidate_sym {
                            let replace = match &existing.enclosing_symbol {
                                Some((cur_span, _)) => new_span < *cur_span,
                                None => true,
                            };
                            if replace {
                                existing.enclosing_symbol = Some((new_span, new_name.clone()));
                            }
                        }
                    })
                    .or_insert_with(|| ExactLineHit {
                        content: raw_line.to_owned(),
                        enclosing_symbol: candidate_sym,
                    });
            }
        }
        if !item_matched {
            approx_items.push(item);
        }
    }

    let signal_file_count = if !exact_files.is_empty() {
        exact_files.len()
    } else if !fts_files.is_empty() {
        fts_files.len()
    } else {
        hybrid_reply
            .items
            .iter()
            .map(|i| &i.relative_path)
            .collect::<HashSet<_>>()
            .len()
    };

    // Stage 2: Exact indexed definition + compact resolved production callers header (post2).
    let (header, def_suggestions, boosted_files) = enrich_definition_and_graph(
        engine,
        index_ops,
        &context,
        &root,
        candidate_symbol.as_deref(),
        &translated.glob_rules,
        prioritize_prod,
        input.include_graph,
        signal_file_count,
    )
    .await;

    // Stage 1b: Targeted exact-completeness gap-fill for cases an entity-level Top-K index
    // cannot exhaustively guarantee (files > 1 MB, dotfiles, preamble `#include`/`import`/`export`,
    // infix substrings like `JSImportDeclaration`, explicit target files, or sparse <=8 file hits).
    // Preserves FTS+Vector file ranking and never bloats broad (>20 file) queries.
    if should_run_exact_gapfill(
        exact_files.len(),
        translated.has_explicit_file_targets,
        translated.all_literal_paths_missing,
    ) && let Ok(rg_reply) = run_rg(
        engine,
        &context,
        &root,
        &query,
        input.case_sensitive,
        false,
        translated.rg_globs.clone(),
        GAPFILL_RG_LIMIT,
    )
    .await
        && !rg_reply.items.is_empty()
    {
        merge_rg_gapfill(
            &mut exact_files,
            &rg_reply.items,
            &query,
            &hybrid_file_rank,
            &boosted_files,
            translated.has_explicit_file_targets,
        );
    }

    // Stage 3A: Tier A exact hits from FTS+Vector initial recall — rank with post2 priority +
    // zg hybrid rank, enrich AST labels, and optionally append compact FTS+Vector supplement.
    if !exact_files.is_empty() {
        let mut out = String::new();
        if !header.is_empty() {
            out.push_str(&header);
            out.push('\n');
        }
        let body_budget = MAX_OUTPUT_BYTES.saturating_sub(out.len()).max(4_000);
        let shown_files = format_hybrid_exact_matches(
            engine,
            &context,
            &root,
            &mut out,
            &query,
            input.case_sensitive,
            exact_files,
            prioritize_prod,
            &boosted_files,
            max_matches,
            body_budget,
        )
        .await;

        let remaining_bytes = MAX_OUTPUT_BYTES.saturating_sub(out.len());
        if shown_files.len() <= RELATED_SUPPLEMENT_MAX_EXACT_FILES
            && remaining_bytes >= 900
            && !approx_items.is_empty()
        {
            let sup_budget = remaining_bytes.min(RELATED_SUPPLEMENT_MAX_BYTES);
            append_related_supplement(
                &mut out,
                &approx_items,
                &shown_files,
                &profile,
                prioritize_prod,
                &boosted_files,
                sup_budget,
            );
        }
        return Ok(CallToolResult::success(vec![ContentBlock::text(out)]));
    }

    // Stage 3B: No exact literal substring inside top-K hybrid items.
    // 3B.1 Path-relaxation ONLY when every explicit literal file_pattern path does not exist.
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
        if let Ok(wide_hybrid) = run_hybrid_search(
            engine,
            index_ops,
            &context,
            &root,
            &query,
            &[],
            candidate_symbol.is_some(),
            25,
        )
        .await
            && !wide_hybrid.items.is_empty()
        {
            let wide_refs: Vec<&ContextItem> = wide_hybrid.items.iter().collect();
            if let Some(approx) = format_approx_hybrid_results(
                &query,
                &wide_refs,
                &profile,
                true,
                &HashSet::new(),
                "[Specified file_patterns path(s) do not exist; top indexed workspace matches (FTS+Vector)]:\n",
                APPROX_RESCUE_MAX_HITS,
                APPROX_RESCUE_MAX_LINES,
                APPROX_RESCUE_MAX_BYTES,
            ) {
                return Ok(CallToolResult::success(vec![ContentBlock::text(approx)]));
            }
        }
    }

    // 3B.2 When searching workspace-wide for a specific identifier and exact text missed,
    // surface close symbol definitions before approximate chunks.
    if header.is_empty()
        && input.file_patterns.is_empty()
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

    // 3B.3 Precision-guarded approximate hybrid (FTS+Vector) recall + Stage 2 header if present.
    let approx_block = format_approx_hybrid_results(
        &query,
        &approx_items,
        &profile,
        prioritize_prod,
        &boosted_files,
        &format!(
            "No exact literal matches for '{query}'.\n[Indexed Hybrid Recall (FTS+Vector; approximate — verify before citing)]:\n"
        ),
        APPROX_RESCUE_MAX_HITS,
        APPROX_RESCUE_MAX_LINES,
        APPROX_RESCUE_MAX_BYTES,
    );

    if !header.is_empty() || approx_block.is_some() {
        let mut out = String::new();
        if !header.is_empty() {
            out.push_str(&header);
            if approx_block.is_some() {
                out.push('\n');
            }
        }
        if let Some(block) = approx_block {
            out.push_str(&block);
        }
        return Ok(CallToolResult::success(vec![ContentBlock::text(out)]));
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

struct ExactLineHit {
    content: String,
    enclosing_symbol: Option<(usize, String)>,
}

struct ExactFileHits {
    best_rank: usize,
    has_exact_case: bool,
    lines: BTreeMap<usize, ExactLineHit>,
}

fn should_run_exact_gapfill(
    exact_file_count: usize,
    has_explicit_file_targets: bool,
    all_literal_paths_missing: bool,
) -> bool {
    !all_literal_paths_missing
        && (exact_file_count == 0
            || has_explicit_file_targets
            || exact_file_count <= SPARSE_EXACT_GAPFILL_MAX_FILES)
}

/// Merges exact literal hits from ripgrep into the FTS+Vector Tier-A exact map while preserving
/// FTS+Vector file ranks and AST `CodeMetadata` labels. When Tier-A already matched and ripgrep
/// finds a broad (>20 file) workspace match, only missing lines in already-recalled files or
/// definition/caller `boosted_files` are added so broad queries stay compact and hybrid-ranked.
fn merge_rg_gapfill(
    exact_files: &mut BTreeMap<PathBuf, ExactFileHits>,
    rg_items: &[ContextItem],
    query: &str,
    hybrid_file_rank: &HashMap<PathBuf, usize>,
    boosted_files: &HashSet<PathBuf>,
    has_explicit_file_targets: bool,
) {
    let rg_file_count = rg_items
        .iter()
        .map(|i| &i.relative_path)
        .collect::<HashSet<_>>()
        .len();
    let merge_all = exact_files.is_empty()
        || has_explicit_file_targets
        || rg_file_count <= GAPFILL_BROAD_FILE_THRESHOLD;

    for item in rg_items {
        let already_present = exact_files.contains_key(&item.relative_path);
        if !merge_all && !already_present && !boosted_files.contains(&item.relative_path) {
            continue;
        }
        let (line_no, _) = item_line_span(item);
        let exact_case = item.content.contains(query);
        let entry = exact_files
            .entry(item.relative_path.clone())
            .or_insert_with(|| ExactFileHits {
                best_rank: hybrid_file_rank
                    .get(&item.relative_path)
                    .copied()
                    .unwrap_or(usize::MAX),
                has_exact_case: false,
                lines: BTreeMap::new(),
            });
        entry.has_exact_case |= exact_case;
        entry.lines.entry(line_no).or_insert_with(|| ExactLineHit {
            content: item.content.clone(),
            enclosing_symbol: None,
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn enrich_definition_and_graph(
    engine: &Arc<ZvecGrep>,
    index_ops: &Arc<dyn IndexOperationProvider>,
    context: &RequestContext<RoleServer>,
    root: &Path,
    candidate_symbol: Option<&str>,
    glob_rules: &[GlobRule],
    prioritize_prod: bool,
    include_graph: bool,
    matched_file_count: usize,
) -> (
    String,
    Vec<zg_engine::api::symbols::SymbolDefinition>,
    HashSet<PathBuf>,
) {
    let mut header = String::new();
    let mut def_suggestions = Vec::new();
    let mut boosted_files: HashSet<PathBuf> = HashSet::new();
    let Some(sym) = candidate_symbol else {
        return (header, def_suggestions, boosted_files);
    };

    let def_req = DefinitionOptions {
        root: Some(root.to_path_buf()),
        symbol: sym.to_owned(),
        globs: glob_rules.to_vec(),
        limit: Some(12),
        preview: DefinitionPreview::Short,
        ..DefinitionOptions::default()
    };
    let def_res = request::run(context, |_, signal| {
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
            .filter(|m| is_high_signal_definition(m, sym, matched_file_count))
            .collect();
        if !prod_matches.is_empty() && prod_matches.len() <= 2 {
            for m in &prod_matches {
                boosted_files.insert(m.symbol.file_path.clone());
            }
            format_definition_header(&mut header, &prod_matches);
            if include_graph {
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
                        root: Some(root.to_path_buf()),
                        symbol: sym.to_owned(),
                        globs: glob_rules.to_vec(),
                        kinds: None,
                        limit: Some(CALLER_CANDIDATE_LIMIT),
                        ..RelationshipOptions::default()
                    };
                    let rel_res = request::run(context, |_, signal| {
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

    (header, def_suggestions, boosted_files)
}

#[allow(clippy::too_many_arguments)]
async fn execute_rg_path(
    engine: &Arc<ZvecGrep>,
    index_ops: &Arc<dyn IndexOperationProvider>,
    input: &CodeSearchInput,
    context: &RequestContext<RoleServer>,
    root: &Path,
    query: &str,
    translated: &TranslatedPatterns,
    prioritize_prod: bool,
    max_matches: usize,
) -> Result<CallToolResult, ErrorData> {
    let candidate_symbol = extract_candidate_symbol(query, input.regex);
    let mut effective_regex = input.regex;
    let mut regex_fallback_note: Option<&'static str> = None;

    let rg_res = run_rg(
        engine,
        context,
        root,
        query,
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
                if let Some(fixed) = escape_lone_braces(query)
                    && let Ok(reply) = run_rg(
                        engine,
                        context,
                        root,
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
                    let alt = literal_alternation_regex(query);
                    if !alt.is_empty()
                        && let Ok(reply) = run_rg(
                            engine,
                            context,
                            root,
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
                        context,
                        root,
                        query,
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

    let (header, def_suggestions, boosted_files) = enrich_definition_and_graph(
        engine,
        index_ops,
        context,
        root,
        candidate_symbol.as_deref(),
        &translated.glob_rules,
        prioritize_prod,
        input.include_graph,
        rg_file_count,
    )
    .await;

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
            context,
            root,
            &mut out,
            query,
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

    if translated.all_literal_paths_missing
        && let Ok(wide_rg) = run_rg(
            engine,
            context,
            root,
            query,
            input.case_sensitive,
            effective_regex,
            Vec::new(),
            80,
        )
        .await
        && !wide_rg.items.is_empty()
    {
        let mut rescue = String::from(
            "[Specified file_patterns path(s) do not exist; top workspace matches (production prioritized)]\n",
        );
        format_rg_matches_enriched(
            engine,
            context,
            root,
            &mut rescue,
            query,
            input.case_sensitive,
            effective_regex,
            &wide_rg,
            true,
            &HashSet::new(),
            25,
            5_000,
        )
        .await;
        return Ok(CallToolResult::success(vec![ContentBlock::text(rescue)]));
    }

    if input.file_patterns.is_empty()
        && !effective_regex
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
async fn run_hybrid_search(
    engine: &Arc<ZvecGrep>,
    index_ops: &Arc<dyn IndexOperationProvider>,
    context: &RequestContext<RoleServer>,
    root: &Path,
    query: &str,
    globs: &[GlobRule],
    prefer_symbol: bool,
    limit: usize,
) -> Result<ContextResult, zg_engine::EngineError> {
    // Passing `query: Some(...)` invokes zg-engine's primary hybrid search: adaptive FTS + Vector
    // recall, RRF fusion, and code-rule ranking. RefreshPolicy::Off avoids background scan overhead.
    let base_req = ContextOptions {
        query: Some(query.to_owned()),
        root: Some(root.to_path_buf()),
        limit: Some(limit),
        auto_update: false,
        refresh: Some(RefreshPolicy::Off),
        prefer_symbol,
        filter: QueryFilter {
            globs: globs.to_vec(),
            ..QueryFilter::default()
        },
        ..ContextOptions::default()
    };
    request::run(context, |progress, signal| {
        let mut req = base_req.clone();
        req.on_progress = progress;
        req.signal = Some(signal);
        let eng = Arc::clone(engine);
        let ops = Arc::clone(index_ops);
        async move { ops.search(&eng, req).await }
    })
    .await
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

/// Formats Tier A exact matching lines extracted from FTS+Vector initial recall using post2's
/// production/boosted/exact-case priority followed by zg's fused FTS+Vector rank.
#[allow(clippy::too_many_arguments)]
async fn format_hybrid_exact_matches(
    engine: &Arc<ZvecGrep>,
    context: &RequestContext<RoleServer>,
    root: &Path,
    out: &mut String,
    query: &str,
    case_sensitive: bool,
    exact_files: BTreeMap<PathBuf, ExactFileHits>,
    prioritize_prod: bool,
    boosted_files: &HashSet<PathBuf>,
    max_matches: usize,
    max_bytes: usize,
) -> HashSet<PathBuf> {
    let sensitivity = if case_sensitive {
        "case-sensitive"
    } else {
        "case-insensitive"
    };
    out.push_str(&format!(
        "Search results for '{query}' ({sensitivity}, indexed FTS+Vector recall):\n"
    ));

    let total_items: usize = exact_files.values().map(|f| f.lines.len()).sum();
    let mut ordered: Vec<(PathBuf, ExactFileHits)> = exact_files.into_iter().collect();
    ordered.sort_by(|(pa, fa), (pb, fb)| {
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
        let exact_a = if !case_sensitive {
            !fa.has_exact_case
        } else {
            false
        };
        let exact_b = if !case_sensitive {
            !fb.has_exact_case
        } else {
            false
        };
        (prio_a, boost_a, exact_a, fa.best_rank, pa)
            .cmp(&(prio_b, boost_b, exact_b, fb.best_rank, pb))
    });

    let total_files = ordered.len();
    let (effective_max_matches, per_file_cap, effective_max_bytes) = if total_files <= 3 {
        (max_matches, max_matches, max_bytes)
    } else if total_files <= 10 {
        (max_matches, 25, max_bytes)
    } else {
        (max_matches, 12, max_bytes)
    };

    // Pass 1: Select exact rows fitting match and byte budgets.
    let mut selected: Vec<(PathBuf, Vec<(usize, String, Option<String>)>)> = Vec::new();
    let mut planned_matches = 0usize;
    let mut planned_bytes = 0usize;
    let mut truncated = false;

    for (path, file_hits) in ordered {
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
        for (line_no, hit) in file_hits.lines {
            if planned_matches >= effective_max_matches
                || chosen_rows.len() >= per_file_cap
                || planned_bytes >= effective_max_bytes
            {
                truncated = true;
                break;
            }
            let clean = sanitize_line(&hit.content);
            let row_est = clean.len() + 14;
            if planned_bytes + row_est > effective_max_bytes && planned_matches > 0 {
                truncated = true;
                break;
            }
            planned_bytes += row_est;
            planned_matches += 1;
            chosen_rows.push((line_no, clean, hit.enclosing_symbol.map(|(_, s)| s)));
        }
        if !chosen_rows.is_empty() {
            selected.push((path, chosen_rows));
        }
    }

    // Pass 2: Look up AST enclosing symbols only for displayed lines whose indexed entity
    // lacked `CodeMetadata` (e.g., file-level chunks).
    let lookup_input: Vec<(PathBuf, Vec<usize>)> = selected
        .iter()
        .take(MAX_ENCLOSING_LOOKUP_FILES)
        .map(|(path, rows)| {
            let missing_lines = rows
                .iter()
                .filter(|(_, _, sym)| sym.is_none())
                .map(|(ln, _, _)| *ln)
                .collect::<Vec<_>>();
            (path.clone(), missing_lines)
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

    // Pass 3: Render grouped by file with compact `[in Scope::func]` headers.
    let mut shown_files: HashSet<PathBuf> = HashSet::new();
    let mut shown_matches = 0usize;
    for (path, rows) in selected {
        shown_files.insert(path.clone());
        out.push_str(&format!("\nFile: {}\n", path.display()));
        let mut last_sym: Option<String> = None;
        for (line_no, clean, meta_sym) in rows {
            let resolved_sym = meta_sym
                .as_deref()
                .or_else(|| enclosing.get(&(path.clone(), line_no)).map(String::as_str));
            match resolved_sym {
                Some(sym) => {
                    if last_sym.as_deref() != Some(sym) {
                        out.push_str(&format!("[in {sym}]\n"));
                        last_sym = Some(sym.to_owned());
                    }
                }
                None => {
                    last_sym = None;
                }
            }
            out.push_str(&format!("{line_no}|{clean}\n"));
            shown_matches += 1;
        }
    }

    if truncated || total_items > shown_matches {
        out.push_str(&format!(
            "\n[Showing {shown_matches} of {total_items}+ exact matches across {total_files} indexed files (production + FTS/Vector prioritized); narrow file_patterns or query for more.]\n"
        ));
    }

    shown_files
}

/// Appends a tightly bounded supplement of non-exact FTS+Vector matches from other production
/// files when exact hits are sparse.
fn append_related_supplement(
    out: &mut String,
    approx_items: &[&ContextItem],
    shown_exact_files: &HashSet<PathBuf>,
    profile: &QueryProfile,
    prioritize_prod: bool,
    boosted_files: &HashSet<PathBuf>,
    max_bytes: usize,
) {
    let mut candidates: Vec<&ContextItem> = approx_items
        .iter()
        .copied()
        .filter(|it| !shown_exact_files.contains(&it.relative_path))
        .filter(|it| !prioritize_prod || symbol_path_priority(&it.relative_path) <= 1)
        .filter(|it| related_supplement_passes_guard(it, profile))
        .collect();
    if candidates.is_empty() {
        return;
    }
    candidates.sort_by(|a, b| {
        let pa = if prioritize_prod {
            symbol_path_priority(&a.relative_path)
        } else {
            0
        };
        let pb = if prioritize_prod {
            symbol_path_priority(&b.relative_path)
        } else {
            0
        };
        let ba = !boosted_files.contains(&a.relative_path);
        let bb = !boosted_files.contains(&b.relative_path);
        (pa, ba, matched_by_tier(a.matched_by), a.rank).cmp(&(
            pb,
            bb,
            matched_by_tier(b.matched_by),
            b.rank,
        ))
    });

    let mut section = String::from("\n[Related Indexed Code (FTS+Vector, non-exact)]:\n");
    let mut shown = 0usize;
    let mut seen_files: HashSet<&Path> = HashSet::new();

    for item in candidates {
        if shown >= RELATED_SUPPLEMENT_MAX_HITS || section.len() >= max_bytes {
            break;
        }
        if !seen_files.insert(item.relative_path.as_path()) {
            continue;
        }
        let block = render_indexed_excerpt(
            shown + 1,
            item,
            &profile.sig_tokens,
            RELATED_SUPPLEMENT_MAX_LINES,
        );
        if section.len() + block.len() > max_bytes && shown > 0 {
            break;
        }
        section.push_str(&block);
        shown += 1;
    }
    if shown > 0 {
        out.push_str(&section);
    }
}

#[allow(clippy::too_many_arguments)]
fn format_approx_hybrid_results(
    _query: &str,
    items: &[&ContextItem],
    profile: &QueryProfile,
    prioritize_prod: bool,
    boosted_files: &HashSet<PathBuf>,
    heading: &str,
    max_hits: usize,
    max_lines: usize,
    max_bytes: usize,
) -> Option<String> {
    let mut candidates: Vec<&ContextItem> = items
        .iter()
        .copied()
        .filter(|it| approx_hit_passes_guard(it, profile))
        .collect();
    if candidates.is_empty() {
        return None;
    }
    if prioritize_prod {
        let prod: Vec<&ContextItem> = candidates
            .iter()
            .copied()
            .filter(|it| symbol_path_priority(&it.relative_path) <= 1)
            .collect();
        if !prod.is_empty() {
            candidates = prod;
        }
    }

    candidates.sort_by(|a, b| {
        let pa = if prioritize_prod {
            symbol_path_priority(&a.relative_path)
        } else {
            0
        };
        let pb = if prioritize_prod {
            symbol_path_priority(&b.relative_path)
        } else {
            0
        };
        let ba = !boosted_files.contains(&a.relative_path);
        let bb = !boosted_files.contains(&b.relative_path);
        (pa, ba, matched_by_tier(a.matched_by), a.rank).cmp(&(
            pb,
            bb,
            matched_by_tier(b.matched_by),
            b.rank,
        ))
    });

    let mut out = String::from(heading);
    let mut shown = 0usize;
    let mut seen_ranges: HashSet<(PathBuf, usize)> = HashSet::new();

    for item in candidates {
        if shown >= max_hits || out.len() >= max_bytes {
            break;
        }
        let (start_line, _) = item_line_span(item);
        if !seen_ranges.insert((item.relative_path.clone(), start_line)) {
            continue;
        }
        let block = render_indexed_excerpt(shown + 1, item, &profile.sig_tokens, max_lines);
        if out.len() + block.len() > max_bytes && shown > 0 {
            break;
        }
        out.push_str(&block);
        shown += 1;
    }

    (shown > 0).then_some(out)
}

fn render_indexed_excerpt(
    ordinal: usize,
    item: &ContextItem,
    sig_tokens: &[String],
    max_lines: usize,
) -> String {
    let (start_line, end_line) = item_line_span(item);
    let sym_suffix = match item_symbol_label(item) {
        Some((Some(kind), name)) => format!("  [in {kind} {name}]"),
        Some((None, name)) => format!("  [in {name}]"),
        None => String::new(),
    };
    let badge = matched_by_badge(item.matched_by);
    let mut block = format!(
        "  {ordinal}. {}:{}-{}{sym_suffix} ({badge})\n",
        item.relative_path.display(),
        start_line,
        end_line
    );

    let lines: Vec<&str> = item.content.lines().collect();
    if !lines.is_empty() {
        let best_idx = if sig_tokens.is_empty() {
            0
        } else {
            lines
                .iter()
                .enumerate()
                .max_by_key(|(_, ln)| {
                    let low = ln.to_ascii_lowercase();
                    sig_tokens.iter().filter(|t| low.contains(t.as_str())).count()
                })
                .map(|(idx, _)| idx)
                .unwrap_or(0)
        };
        let win_start = best_idx.saturating_sub(2);
        let win_end = (win_start + max_lines).min(lines.len());
        for (offset, ln) in lines[win_start..win_end].iter().enumerate() {
            let line_no = start_line + win_start + offset;
            block.push_str(&format!("    {line_no} | {}\n", sanitize_line(ln)));
        }
        if win_end < lines.len() {
            block.push_str("    ...\n");
        }
    }
    block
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
    use zg_engine::api::{
        context::result::{CodeMetadata, ContextItemKind, ContextItemStatus},
        symbols::SymbolDefinition,
    };

    fn make_context_item(
        path: &str,
        start_line: usize,
        end_line: usize,
        content: &str,
        symbol_name: Option<&str>,
        scope: Option<&str>,
        matched_by: MatchedBy,
        rank: usize,
    ) -> ContextItem {
        ContextItem {
            kind: ContextItemKind::IndexedEntity,
            rank,
            absolute_path: PathBuf::from(format!("/repo/{path}")),
            relative_path: PathBuf::from(path),
            range: ContentRange::Text {
                start_line,
                end_line,
                start_byte_offset: 0,
                end_byte_offset: content.len(),
                start_byte_column: 0,
                end_byte_column: 0,
            },
            excerpt_range: None,
            content_range: ContentRange::Text {
                start_line,
                end_line,
                start_byte_offset: 0,
                end_byte_offset: content.len(),
                start_byte_column: 0,
                end_byte_column: 0,
            },
            match_ranges: Vec::new(),
            content_windows: Vec::new(),
            pdf_boxes: Vec::new(),
            content: content.to_owned(),
            outline: None,
            content_role: None,
            status: ContextItemStatus::Fresh,
            score: Some(0.5),
            matched_by,
            metadata: symbol_name.map(|name| {
                EntityMetadata::Code(CodeMetadata {
                    symbol_type: Some(SymbolType::Function),
                    symbol_name: Some(name.to_owned()),
                    scope: scope.map(str::to_owned),
                    ..CodeMetadata::default()
                })
            }),
            entity_id: None,
            container: None,
            trace: None,
            query_groups: Vec::new(),
            selection_reason: None,
            coverage_group: None,
        }
    }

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
    fn routes_regex_vs_hybrid_queries_cleanly() {
        assert!(!needs_regex_engine("getCentroidIterator", false));
        assert!(!needs_regex_engine("std::shared_ptr<ThreadPool> pool", false));
        assert!(!needs_regex_engine("getCentroidIterator", true));
        assert!(needs_regex_engine("canRead\\(|canWrite\\(", true));
        assert!(needs_regex_engine("foo.*bar", true));
        assert!(needs_regex_engine("nats.Client{", true));
    }

    #[test]
    fn guards_approx_hybrid_results_for_negative_checks_and_rescues_phrases() {
        // Plain single non-existent identifier: loose vector neighbor MUST be rejected.
        let neg_profile = analyze_query("CENTROID_SAMPLING_PERCENTAGE");
        assert!(neg_profile.is_plain_single_ident);
        let loose_neighbor = make_context_item(
            "src/IVF.java",
            10,
            20,
            "static final int CENTROID_OVERSAMPLING = 4;",
            Some("CENTROID_OVERSAMPLING"),
            Some("IVF"),
            MatchedBy::Vector,
            1,
        );
        assert!(!approx_hit_passes_guard(&loose_neighbor, &neg_profile));

        // Close symbol name for single identifier IS allowed.
        let close_profile = analyze_query("handleRetry");
        let close_sym = make_context_item(
            "src/Retry.java",
            10,
            20,
            "void handleRetryWithBackoff() {}",
            Some("handleRetryWithBackoff"),
            Some("Client"),
            MatchedBy::FtsAndVector,
            1,
        );
        assert!(approx_hit_passes_guard(&close_sym, &close_profile));

        // Multi-word split-line signature IS rescued via FTS+Vector.
        let sig_profile = analyze_query("bool ReaderHolder::pullChunk");
        let sig_hit = make_context_item(
            "src/ReaderHolder.cpp",
            40,
            52,
            "bool\nReaderHolder::pullChunk(Chunk & out) { return true; }",
            Some("pullChunk"),
            Some("ReaderHolder"),
            MatchedBy::FtsAndVector,
            1,
        );
        assert!(approx_hit_passes_guard(&sig_hit, &sig_profile));

        // Natural-language query accepts top-ranked semantic Vector hit.
        let nl_profile = analyze_query("cleanup leaked thread resources");
        assert!(nl_profile.is_natural_language);
        let vec_hit = make_context_item(
            "src/Pool.cpp",
            80,
            95,
            "void ThreadPool::shutdown() { joinAll(); }",
            Some("shutdown"),
            Some("ThreadPool"),
            MatchedBy::Vector,
            2,
        );
        assert!(approx_hit_passes_guard(&vec_hit, &nl_profile));
    }

    #[test]
    fn formats_approx_hybrid_prioritizing_production_boosted_and_dual_route() {
        let profile = analyze_query("bool ReaderHolder::pullChunk");
        let test_hit = make_context_item(
            "tests/reader_holder_test.cpp",
            10,
            15,
            "ReaderHolder::pullChunk test",
            Some("testPull"),
            None,
            MatchedBy::FtsAndVector,
            1,
        );
        let prod_fts = make_context_item(
            "src/ReaderHolder.cpp",
            40,
            45,
            "bool\nReaderHolder::pullChunk(Chunk & out)",
            Some("pullChunk"),
            Some("ReaderHolder"),
            MatchedBy::Fts,
            3,
        );
        let prod_dual = make_context_item(
            "src/StreamReader.cpp",
            20,
            26,
            "bool ReaderHolder::pullChunkWrapper()",
            Some("pullChunkWrapper"),
            Some("ReaderHolder"),
            MatchedBy::FtsAndVector,
            2,
        );
        let items = vec![&test_hit, &prod_fts, &prod_dual];
        let mut boosted = HashSet::new();
        boosted.insert(PathBuf::from("src/ReaderHolder.cpp"));
        let formatted = format_approx_hybrid_results(
            "bool ReaderHolder::pullChunk",
            &items,
            &profile,
            true,
            &boosted,
            "Heading:\n",
            5,
            8,
            4_000,
        )
        .expect("formatted");
        // Boosted production file ranks ahead of non-boosted production file; test file filtered out.
        let pos_boosted = formatted.find("src/ReaderHolder.cpp").unwrap();
        let pos_dual = formatted.find("src/StreamReader.cpp").unwrap();
        assert!(pos_boosted < pos_dual);
        assert!(!formatted.contains("tests/reader_holder_test.cpp"));
        assert!(formatted.contains("[in function ReaderHolder::pullChunk]"));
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

        let missing = translate_file_patterns(dir.path(), &["src/nonexistent/foo.cpp".into()]);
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
        assert!(is_high_signal_definition(
            &field,
            "CheckpointTracker::taskId",
            30
        ));
        assert!(is_high_signal_definition(&field, "taskId", 3));

        let all_caps = DefinitionMatch {
            symbol_kind: Some("value".into()),
            ..field.clone()
        };
        assert!(is_high_signal_definition(
            &all_caps,
            "REACT_ACTIVITY_TYPE",
            25
        ));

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
                    make_edge(
                        GraphEdgeKind::Calls,
                        Some("buildJoinTree"),
                        "src/Join.cpp",
                        87,
                    ),
                    make_edge(
                        GraphEdgeKind::Calls,
                        Some("buildJoinTree"),
                        "src/Join.cpp",
                        99,
                    ),
                    make_edge(
                        GraphEdgeKind::Implements,
                        Some("CustomMod"),
                        "src/Custom.cpp",
                        5,
                    ),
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
        let pos_impl = out
            .find("CustomMod [implements]  src/Custom.cpp:5")
            .unwrap();
        let pos_decl = out.find("DB::Table [declares]  src/Table.h:10").unwrap();
        let pos_imp = out.find("(file-level) [imports]  src/imp.cpp:1").unwrap();
        assert!(pos_call < pos_decl && pos_impl < pos_decl && pos_decl < pos_imp);
        // Duplicate call site in the same function/file is deduplicated.
        assert!(!out.contains("src/Join.cpp:99"));
        assert!(boosted.contains(&PathBuf::from("src/Join.cpp")));
        assert!(boosted.contains(&PathBuf::from("src/Table.h")));
    }

    #[test]
    fn detects_explicit_file_targets_and_merges_gapfill_preserving_hybrid_rank() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("src")).expect("mkdir");
        std::fs::write(dir.path().join("src/a.cpp"), "").expect("write");

        let explicit = translate_file_patterns(dir.path(), &["src/a.cpp".into()]);
        assert!(explicit.has_explicit_file_targets);
        assert!(!explicit.all_literal_paths_missing);

        let dir_only = translate_file_patterns(dir.path(), &["src/".into()]);
        assert!(!dir_only.has_explicit_file_targets);

        let glob_only = translate_file_patterns(dir.path(), &["src/*.cpp".into()]);
        assert!(!glob_only.has_explicit_file_targets);

        assert!(should_run_exact_gapfill(0, false, false));
        assert!(should_run_exact_gapfill(5, false, false));
        assert!(!should_run_exact_gapfill(12, false, false));
        assert!(should_run_exact_gapfill(12, true, false));
        assert!(!should_run_exact_gapfill(0, false, true));

        // Merge preserves FTS+Vector rank and existing AST label while filling missing files.
        let mut exact_files: BTreeMap<PathBuf, ExactFileHits> = BTreeMap::new();
        let mut existing_lines = BTreeMap::new();
        existing_lines.insert(
            10,
            ExactLineHit {
                content: "void balloonArrow() {}".into(),
                enclosing_symbol: Some((5, "TechDraw::balloonArrow".into())),
            },
        );
        exact_files.insert(
            PathBuf::from("src/a.cpp"),
            ExactFileHits {
                best_rank: 2,
                has_exact_case: true,
                lines: existing_lines,
            },
        );
        let mut hybrid_rank = HashMap::new();
        hybrid_rank.insert(PathBuf::from("src/Preferences.h"), 7);
        let boosted: HashSet<PathBuf> = [PathBuf::from("src/Preferences.h")].into_iter().collect();

        let rg_items = vec![
            make_context_item(
                "src/a.cpp",
                10,
                10,
                "void balloonArrow() {}",
                None,
                None,
                MatchedBy::Lexical,
                1,
            ),
            make_context_item(
                "src/Preferences.h",
                42,
                42,
                "static int balloonArrow();",
                None,
                None,
                MatchedBy::Lexical,
                2,
            ),
            make_context_item(
                "src/unindexed.cpp",
                8,
                8,
                "int x = balloonArrow();",
                None,
                None,
                MatchedBy::Lexical,
                3,
            ),
        ];
        merge_rg_gapfill(
            &mut exact_files,
            &rg_items,
            "balloonArrow",
            &hybrid_rank,
            &boosted,
            false,
        );
        // Existing line retains AST metadata label and rank 2.
        assert_eq!(exact_files[&PathBuf::from("src/a.cpp")].best_rank, 2);
        assert_eq!(
            exact_files[&PathBuf::from("src/a.cpp")].lines[&10]
                .enclosing_symbol
                .as_ref()
                .map(|(_, s)| s.as_str()),
            Some("TechDraw::balloonArrow")
        );
        // Missing Preferences.h rescued with its FTS+Vector rank (7).
        assert_eq!(
            exact_files[&PathBuf::from("src/Preferences.h")].best_rank,
            7
        );
        assert!(exact_files[&PathBuf::from("src/Preferences.h")]
            .lines
            .contains_key(&42));
        // Unindexed file rescued with usize::MAX rank (sorted after hybrid-ranked files).
        assert_eq!(
            exact_files[&PathBuf::from("src/unindexed.cpp")].best_rank,
            usize::MAX
        );
    }
}
