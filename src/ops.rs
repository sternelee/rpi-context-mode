//! Tool handlers for rpi-context-mode.

use crate::config;
use crate::exec::{self, BatchCommand, ExecRequest};
use crate::fetch;
use crate::store::{render_hit, IndexResult, SearchResult, SortMode, Store, StoreStats};
use crate::util::{extract_snippet, matches_any, query_tokens, truncate_bytes, truncate_chars};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const INTENT_SEARCH_THRESHOLD: usize = 5_000;
pub const LARGE_OUTPUT_THRESHOLD: usize = 100 * 1024;
pub const MAX_SEARCH_OUTPUT: usize = 40 * 1024;
pub const MAX_BATCH_OUTPUT: usize = 80 * 1024;
const MAX_CODE_BYTES: usize = 512 * 1024;
const MAX_QUERY_BYTES: usize = 500;
const MAX_SOURCE_BYTES: usize = 300;
const FETCH_TTL_MS: i64 = 24 * 60 * 60 * 1000;
const FETCH_PREVIEW_LIMIT: usize = 3072;

#[derive(Debug, Clone)]
pub struct ToolResult {
    pub text: String,
    pub is_error: bool,
    pub details: Value,
}

impl ToolResult {
    fn ok(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
            details: Value::Null,
        }
    }

    fn err(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
            details: Value::Null,
        }
    }

    fn with_details(mut self, details: Value) -> Self {
        self.details = details;
        self
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn format_kb(bytes: usize) -> String {
    format!("{:.1}KB", bytes as f64 / 1024.0)
}

fn opt_string(params: &Value, key: &str) -> Result<Option<String>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

fn req_string(params: &Value, key: &str) -> Result<String, String> {
    opt_string(params, key)?.ok_or_else(|| format!("`{key}` is required"))
}

fn opt_u64(params: &Value, key: &str) -> Result<Option<u64>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .or_else(|| number.as_f64().map(|value| value.max(0.0) as u64))
            .map(Some)
            .ok_or_else(|| format!("`{key}` must be a non-negative number")),
        Some(Value::String(value)) => value
            .trim()
            .parse::<u64>()
            .map(Some)
            .map_err(|_| format!("`{key}` must be a non-negative integer")),
        Some(_) => Err(format!("`{key}` must be a number")),
    }
}

fn opt_bool(params: &Value, key: &str) -> Result<Option<bool>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(Value::String(value)) => match value.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Ok(Some(true)),
            "false" | "0" | "no" => Ok(Some(false)),
            _ => Err(format!("`{key}` must be a boolean")),
        },
        Some(_) => Err(format!("`{key}` must be a boolean")),
    }
}

fn string_list(params: &Value, key: &str) -> Result<Option<Vec<String>>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Ok(Some(Vec::new()))
            } else if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                if let Some(items) = parsed.as_array() {
                    return Ok(Some(
                        items
                            .iter()
                            .map(|item| {
                                item.as_str()
                                    .map(str::to_string)
                                    .ok_or_else(|| format!("`{key}` entries must be strings"))
                            })
                            .collect::<Result<Vec<_>, _>>()?,
                    ));
                }
                Ok(Some(vec![value.clone()]))
            } else {
                Ok(Some(vec![value.clone()]))
            }
        }
        Some(Value::Array(items)) => Ok(Some(
            items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| format!("`{key}` entries must be strings"))
                })
                .collect::<Result<Vec<_>, _>>()?,
        )),
        Some(_) => Err(format!("`{key}` must be an array of strings")),
    }
}

fn validate_source(source: &str) -> Result<(), String> {
    if source.trim().is_empty() {
        return Err("`source` must not be blank".into());
    }
    if source.len() > MAX_SOURCE_BYTES {
        return Err(format!(
            "`source` is too long (max {MAX_SOURCE_BYTES} bytes)"
        ));
    }
    Ok(())
}

fn record_metric(store: &Store, key: &str, delta: i64) {
    let _ = store.add_metric(key, delta);
}

pub fn dispatch(
    tool: &str,
    params: &Value,
    cancel: Option<&AtomicBool>,
) -> Result<ToolResult, String> {
    let root = config::project_root(params);
    let root = config::canonical_project_root(&root);
    let store_path = Store::path(&root);
    if tool == "ctx_doctor" {
        return Ok(doctor(&root, &store_path));
    }
    let store = Store::open(&root)?;
    record_metric(&store, &format!("calls.{tool}"), 1);
    if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return Err("cancelled".into());
    }
    match tool {
        "ctx_execute" => ctx_execute(&root, &store, params, cancel),
        "ctx_execute_file" => ctx_execute_file(&root, &store, params, cancel),
        "ctx_batch_execute" => ctx_batch_execute(&root, &store, params, cancel),
        "ctx_index" => ctx_index(&root, &store, params, cancel),
        "ctx_search" => ctx_search(&root, &store, params),
        "ctx_fetch_and_index" => ctx_fetch_and_index(&root, &store, params, cancel),
        "ctx_stats" => Ok(ctx_stats(&root, &store)),
        "ctx_purge" => ctx_purge(&root, &store, params),
        "ctx_upgrade" => Ok(ctx_upgrade()),
        "ctx_insight" => Ok(ctx_insight(&root, &store)),
        _ => Err(format!("unknown tool: {tool}")),
    }
}

// ── ctx_execute ────────────────────────────────────────────────────────────

fn parse_timeout(params: &Value, default: u64) -> Result<u64, String> {
    let timeout = opt_u64(params, "timeout")?.unwrap_or(default);
    if !(100..=exec::MAX_EXEC_TIMEOUT_MS).contains(&timeout) {
        return Err(format!(
            "`timeout` must be between 100 and {} milliseconds",
            exec::MAX_EXEC_TIMEOUT_MS
        ));
    }
    Ok(timeout)
}

fn validate_language(params: &Value) -> Result<String, String> {
    let language = req_string(params, "language")?;
    let lower = language.trim().to_ascii_lowercase();
    if !exec::LANGUAGES.contains(&lower.as_str()) {
        return Err(format!(
            "unsupported language `{language}` (supported: {})",
            exec::LANGUAGES.join(", ")
        ));
    }
    Ok(lower)
}

fn build_echo(language: &str, code: &str, path: Option<&str>) -> String {
    let header = path
        .map(|path| format!("path={path}\n"))
        .unwrap_or_default();
    let shown = if code.chars().count() > 2000 {
        format!("{}… (truncated)", truncate_chars(code, 2000))
    } else {
        code.to_string()
    };
    let fence = if language == "shell" { "sh" } else { language };
    format!("{header}```{fence}\n{shown}\n```\n\n")
}

fn combine_output(stdout: &str, stderr: &str) -> String {
    match (stdout.trim_end().is_empty(), stderr.trim_end().is_empty()) {
        (false, false) => format!("{}\n{}", stdout.trim_end_matches('\n'), stderr),
        (false, true) => stdout.to_string(),
        (true, false) => stderr.to_string(),
        (true, true) => String::new(),
    }
}

fn intent_search(
    store: &Store,
    output: &str,
    intent: &str,
    source: &str,
    prefix: &str,
    is_error: bool,
) -> Result<ToolResult, String> {
    let indexed = store.index_content(source, "exec", "", output)?;
    record_metric(store, "bytes_indexed", indexed.bytes as i64);
    let results = store.search(
        intent,
        5,
        None,
        None,
        SortMode::Relevance,
        Some(indexed.source_id),
    )?;
    let total_lines = output.lines().count();
    let terms = store.distinctive_terms(indexed.source_id);
    let mut lines = vec![format!(
        "Indexed {} sections from \"{}\" into knowledge base.",
        indexed.total_chunks, source
    )];
    if results.is_empty() {
        lines.push(format!(
            "No sections matched intent \"{intent}\" in {total_lines}-line output ({}).",
            format_kb(output.len())
        ));
    } else {
        lines.push(format!(
            "{} sections matched \"{intent}\" ({total_lines} lines, {}):",
            results.len(),
            format_kb(output.len())
        ));
        lines.push(String::new());
        for result in &results {
            let preview = truncate_chars(result.content.lines().next().unwrap_or("").trim(), 120);
            lines.push(format!("  - {}: {}", result.title, preview));
        }
    }
    if !terms.is_empty() {
        lines.push(String::new());
        lines.push(format!("Searchable terms: {}", terms.join(", ")));
    }
    lines.push(String::new());
    lines.push("Use ctx_search(queries: [...]) to retrieve full content of any section.".into());
    let text = format!("{prefix}{}", lines.join("\n"));
    let result = if is_error {
        ToolResult::err(text)
    } else {
        ToolResult::ok(text)
    };
    Ok(result.with_details(json!({
        "indexed": true,
        "source": source,
        "chunks": indexed.total_chunks,
        "matched": results.len(),
    })))
}

#[allow(clippy::too_many_arguments)]
fn handle_exec_output(
    store: &Store,
    output: &str,
    language: &str,
    intent: Option<&str>,
    source: &str,
    prefix: &str,
    timed_out: bool,
    backgrounded: bool,
    timeout_ms: u64,
    exit_code: i32,
    stderr: &str,
) -> Result<ToolResult, String> {
    record_metric(store, "bytes_sandboxed", output.len() as i64);
    if backgrounded {
        let partial = output.trim();
        if !partial.is_empty() {
            return Ok(ToolResult::ok(format!(
                "{prefix}{partial}\n\n_(process backgrounded after {timeout_ms}ms — still running)_"
            )));
        }
        return Ok(ToolResult::ok(format!(
            "{prefix}_(process backgrounded after {timeout_ms}ms — still running; no output captured yet)_"
        )));
    }
    if timed_out {
        let partial = output.trim();
        if !partial.is_empty() {
            return Ok(ToolResult::ok(format!(
                "{prefix}{partial}\n\n_(timed out after {timeout_ms}ms — partial output shown above)_"
            )));
        }
        let result = ToolResult::err(format!(
            "{prefix}Execution timed out after {timeout_ms}ms\n\nstderr:\n{stderr}"
        ));
        return Ok(result.with_details(json!({"timedOut": true, "timeoutMs": timeout_ms})));
    }

    let mut is_error = exit_code != 0;
    let actionable = if output.trim().is_empty() {
        "(no output)".to_string()
    } else {
        output.to_string()
    };
    let intent_text = intent.map(str::trim).filter(|value| !value.is_empty());

    if let Some(intent) = intent_text {
        if actionable.len() > INTENT_SEARCH_THRESHOLD {
            let source_label = if is_error {
                format!("{source}:error")
            } else {
                source.to_string()
            };
            return intent_search(store, &actionable, intent, &source_label, prefix, is_error);
        }
    }
    if actionable.len() > LARGE_OUTPUT_THRESHOLD {
        let source_label = source.to_string();
        let indexed = store.index_content(&source_label, "exec", "", &actionable)?;
        record_metric(store, "bytes_indexed", indexed.bytes as i64);
        let text = format!(
            "{prefix}Indexed {} sections ({} with code) from: {}\nUse ctx_search(queries: [\"...\"]) to query this content. Use source: \"{}\" to scope results.",
            indexed.total_chunks, indexed.code_chunks, indexed.label, indexed.label
        );
        return Ok(ToolResult::ok(text).with_details(json!({
            "indexed": true,
            "source": source_label,
            "chunks": indexed.total_chunks,
            "exitCode": exit_code,
        })));
    }
    if is_error && actionable == "(no output)" {
        is_error = true;
    }
    let mut text = format!("{prefix}{actionable}");
    if is_error && actionable != "(no output)" {
        text.push_str(&format!("\n\n_(exit code {exit_code})_"));
    }
    let result = if is_error {
        ToolResult::err(text)
    } else {
        ToolResult::ok(text)
    };
    Ok(result.with_details(json!({
        "exitCode": exit_code,
        "bytes": actionable.len(),
        "language": language,
    })))
}

fn ctx_execute(
    root: &Path,
    store: &Store,
    params: &Value,
    cancel: Option<&AtomicBool>,
) -> Result<ToolResult, String> {
    let language = validate_language(params)?;
    let code = req_string(params, "code")?;
    if code.is_empty() {
        return Err("`code` must not be empty".into());
    }
    if code.len() > MAX_CODE_BYTES {
        return Err(format!(
            "`code` is too large ({} bytes; max {MAX_CODE_BYTES})",
            code.len()
        ));
    }
    if language == "shell" {
        config::check_shell_command(&code)?;
    }
    let timeout_ms = parse_timeout(params, exec::DEFAULT_EXEC_TIMEOUT_MS)?;
    let background = opt_bool(params, "background")?.unwrap_or(false);
    let cwd = match opt_string(params, "cwd")? {
        Some(raw) if !raw.trim().is_empty() => Some(config::resolve_project_contained(root, &raw)?),
        _ => None,
    };
    let intent = opt_string(params, "intent")?;
    if let Some(intent) = &intent {
        if intent.len() > 2000 {
            return Err("`intent` is too long (max 2000 bytes)".into());
        }
    }
    let request = ExecRequest {
        language: language.clone(),
        code: code.clone(),
        timeout_ms,
        background,
        cwd,
        project_root: root.to_path_buf(),
    };
    let result = exec::execute(&request, cancel)?;
    let mut output = combine_output(&result.stdout, &result.stderr);
    if result.cap_exceeded {
        output.push_str(&format!(
            "\n[output capped at {} bytes — process killed]",
            exec::MAX_OUTPUT_BYTES
        ));
    }
    let echo = build_echo(&language, &code, None);
    let source = format!("execute:{language}");
    handle_exec_output(
        store,
        &output,
        &language,
        intent.as_deref(),
        &source,
        &echo,
        result.timed_out,
        result.backgrounded,
        timeout_ms,
        result.exit_code,
        &result.stderr,
    )
}

fn ctx_execute_file(
    root: &Path,
    store: &Store,
    params: &Value,
    cancel: Option<&AtomicBool>,
) -> Result<ToolResult, String> {
    let raw_path = req_string(params, "path")?;
    let path = config::resolve_project_contained(root, &raw_path)?;
    config::check_index_path(&path, root)?;
    let language = validate_language(params)?;
    let code = req_string(params, "code")?;
    if code.is_empty() {
        return Err("`code` must not be empty".into());
    }
    if code.len() > MAX_CODE_BYTES {
        return Err(format!("`code` is too large (max {MAX_CODE_BYTES} bytes)"));
    }
    if language == "shell" {
        config::check_shell_command(&code)?;
    }
    let timeout_ms = parse_timeout(params, exec::DEFAULT_EXEC_TIMEOUT_MS)?;
    let intent = opt_string(params, "intent")?;
    let result = exec::execute_file(root, &path, &language, &code, timeout_ms, cancel)?;
    if result.timed_out {
        return Ok(ToolResult::err(format!(
            "Timed out processing {} after {timeout_ms}ms",
            path.display()
        )));
    }
    let mut output = combine_output(&result.stdout, &result.stderr);
    if result.cap_exceeded {
        output.push_str(&format!(
            "\n[output capped at {} bytes — process killed]",
            exec::MAX_OUTPUT_BYTES
        ));
    }
    let echo = build_echo(&language, &code, Some(&raw_path));
    let relative = config::workspace_relative(&path, root);
    let source = format!("file:{relative}");
    handle_exec_output(
        store,
        &output,
        &language,
        intent.as_deref(),
        &source,
        &echo,
        false,
        false,
        timeout_ms,
        result.exit_code,
        &result.stderr,
    )
}

// ── ctx_batch_execute ───────────────────────────────────────────────────────

struct ParsedBatchCommand {
    label: String,
    command: String,
}

fn parse_commands(params: &Value) -> Result<Vec<ParsedBatchCommand>, String> {
    let Some(value) = params.get("commands") else {
        return Err("`commands` is required".into());
    };
    let items = match value {
        Value::Array(items) => items,
        Value::String(text) => {
            let trimmed = text.trim();
            let parsed: Value = serde_json::from_str(trimmed)
                .map_err(|_| "`commands` must be an array of command objects".to_string())?;
            return parse_commands(&json!({"commands": parsed}));
        }
        _ => return Err("`commands` must be an array".into()),
    };
    if items.is_empty() {
        return Err("`commands` must contain at least one command".into());
    }
    if items.len() > 16 {
        return Err("`commands` supports at most 16 entries".into());
    }
    let mut out = Vec::new();
    for (index, item) in items.iter().enumerate() {
        match item {
            Value::String(command) => {
                if command.trim().is_empty() {
                    return Err(format!("command #{} is empty", index + 1));
                }
                if command.len() > 8192 {
                    return Err(format!(
                        "command #{} is too long (max 8192 bytes)",
                        index + 1
                    ));
                }
                out.push(ParsedBatchCommand {
                    label: format!("cmd{}", index + 1),
                    command: command.clone(),
                });
            }
            Value::Object(map) => {
                let command = map
                    .get("command")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        format!("command #{} is missing a non-empty `command`", index + 1)
                    })?;
                if command.len() > 8192 {
                    return Err(format!(
                        "command #{} is too long (max 8192 bytes)",
                        index + 1
                    ));
                }
                let label = map
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(truncate_chars_owned)
                    .unwrap_or_else(|| format!("cmd{}", index + 1));
                out.push(ParsedBatchCommand {
                    label,
                    command: command.to_string(),
                });
            }
            _ => return Err(format!("command #{} must be a string or object", index + 1)),
        }
    }
    Ok(out)
}

fn truncate_chars_owned(value: &str) -> String {
    truncate_chars(value, 120)
}

fn ctx_batch_execute(
    root: &Path,
    store: &Store,
    params: &Value,
    cancel: Option<&AtomicBool>,
) -> Result<ToolResult, String> {
    let commands = parse_commands(params)?;
    for command in &commands {
        config::check_shell_command(&command.command)?;
    }
    let queries =
        string_list(params, "queries")?.ok_or_else(|| "`queries` is required".to_string())?;
    if queries.is_empty() {
        return Err("`queries` must contain at least one non-empty query".into());
    }
    if queries.len() > 8 {
        return Err("`queries` supports at most 8 entries".into());
    }
    for query in &queries {
        if query.trim().is_empty() || query.len() > MAX_QUERY_BYTES {
            return Err(format!(
                "each query must be non-blank and at most {MAX_QUERY_BYTES} bytes"
            ));
        }
    }
    let timeout_ms = parse_timeout(params, 60_000)?;
    let concurrency = opt_u64(params, "concurrency")?.unwrap_or(1).clamp(1, 8) as usize;
    let cwd = match opt_string(params, "cwd")? {
        Some(raw) if !raw.trim().is_empty() => Some(config::resolve_project_contained(root, &raw)?),
        _ => None,
    };
    let global_scope = match opt_string(params, "query_scope")?.as_deref() {
        None | Some("batch") => false,
        Some("global") => true,
        Some(other) => {
            return Err(format!(
                "`query_scope` must be 'batch' or 'global', got '{other}'"
            ))
        }
    };

    let batch_commands: Vec<BatchCommand> = commands
        .iter()
        .map(|command| BatchCommand {
            label: command.label.clone(),
            command: command.command.clone(),
        })
        .collect();
    let outcome = exec::run_batch(&batch_commands, timeout_ms, concurrency, cwd, root, cancel);
    if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return Err("batch execution cancelled".into());
    }
    let mut stdout = outcome.outputs.join("\n");
    if stdout.len() > 8 * 1024 * 1024 {
        stdout = truncate_bytes(&stdout, 8 * 1024 * 1024);
        stdout.push_str("\n[combined batch output truncated at 8 MiB]");
    }
    let total_bytes = stdout.len();
    let total_lines = stdout.lines().count();
    let label_part = commands
        .iter()
        .map(|command| command.label.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let source = format!("batch:{}", truncate_chars(&label_part, 80));
    let mut inventory = vec!["## Commands".to_string(), String::new()];
    for command in &commands {
        inventory.push(format!(
            "- {}: `{}`",
            command.label,
            truncate_chars(command.command.trim(), 200)
        ));
    }

    if stdout.trim().is_empty() {
        let text = format!(
            "Executed {} commands ({} lines, {}). No output captured.\n\n{}",
            commands.len(),
            total_lines,
            format_kb(total_bytes),
            inventory.join("\n")
        );
        return Ok(ToolResult::ok(text));
    }

    let indexed: IndexResult = store.index_content(&source, "batch", "", &stdout)?;
    record_metric(store, "bytes_sandboxed", total_bytes as i64);
    record_metric(store, "bytes_indexed", indexed.bytes as i64);
    let chunks = store.chunks_for_source(indexed.source_id)?;
    let mut sections = vec!["## Indexed Sections".to_string(), String::new()];
    for chunk in &chunks {
        sections.push(format!(
            "- {} ({})",
            chunk.title,
            format_kb(chunk.content.len())
        ));
    }
    let mut query_sections: Vec<String> = Vec::new();
    let mut output_size = 0usize;
    for query in &queries {
        if output_size > MAX_BATCH_OUTPUT {
            query_sections.push(format!(
                "## {query}\n(output cap reached — use ctx_search(queries: [\"{query}\"]) for details)\n"
            ));
            continue;
        }
        let results = store.search(
            query,
            3,
            None,
            None,
            SortMode::Relevance,
            if global_scope {
                None
            } else {
                Some(indexed.source_id)
            },
        )?;
        query_sections.push(format!("## {query}"));
        query_sections.push(String::new());
        if results.is_empty() {
            query_sections.push("No matching sections found.".into());
            query_sections.push(String::new());
            continue;
        }
        for result in &results {
            let snippet = render_hit(query, result, 3000);
            output_size += snippet.len();
            query_sections.push(snippet);
        }
    }
    let terms = store.distinctive_terms(indexed.source_id);
    let mut lines = vec![
        format!(
            "Executed {} commands ({} lines, {}). Indexed {} sections. Searched {} queries.",
            commands.len(),
            total_lines,
            format_kb(total_bytes),
            indexed.total_chunks,
            queries.len()
        ),
        String::new(),
        inventory.join("\n"),
        String::new(),
        sections.join("\n"),
        String::new(),
        query_sections.join("\n"),
    ];
    if !terms.is_empty() {
        lines.push(format!(
            "\nSearchable terms for follow-up: {}",
            terms.join(", ")
        ));
    }
    if global_scope {
        lines.push(
            "\n> **Scope:** Queries searched the entire persistent index (query_scope: \"global\")."
                .into(),
        );
    } else {
        lines.push(
            "\n> **Tip:** Results are scoped to this batch only. To search across all indexed sources, use `ctx_search(queries: [...])` or call ctx_batch_execute with `query_scope: \"global\"`."
                .into(),
        );
    }
    let result = ToolResult::ok(lines.join("\n"));
    Ok(result.with_details(json!({
        "commands": commands.len(),
        "chunks": indexed.total_chunks,
        "source": source,
        "timedOut": outcome.timed_out,
    })))
}

// ── ctx_index ───────────────────────────────────────────────────────────────

fn ctx_index(
    root: &Path,
    store: &Store,
    params: &Value,
    cancel: Option<&AtomicBool>,
) -> Result<ToolResult, String> {
    let content = opt_string(params, "content")?;
    let path_raw = opt_string(params, "path")?;
    if content.is_none() && path_raw.is_none() {
        return Ok(ToolResult::err(
            "Error: ctx_index needs at least one input — `content` (inline text) or `path` (file or directory).",
        ));
    }
    let source_opt = opt_string(params, "source")?;
    if let Some(source) = &source_opt {
        validate_source(source)?;
    }

    if let Some(content) = content {
        if content.trim().is_empty() {
            return Ok(ToolResult::err("Error: `content` must not be empty."));
        }
        let label = source_opt.clone().unwrap_or_else(|| "inline".to_string());
        let indexed = store.index_content(&label, "inline", "", &content)?;
        record_metric(store, "bytes_indexed", indexed.bytes as i64);
        let text = format!(
            "Indexed {} sections ({} with code) from: {}\nUse ctx_search(queries: [\"...\"]) to query this content. Use source: \"{}\" to scope results.",
            indexed.total_chunks, indexed.code_chunks, indexed.label, indexed.label
        );
        return Ok(ToolResult::ok(text).with_details(json!({
            "source": indexed.label,
            "chunks": indexed.total_chunks,
            "bytes": indexed.bytes,
        })));
    }

    let raw_path = path_raw.unwrap_or_default();
    if raw_path.trim().is_empty() {
        return Err("`path` must not be empty".into());
    }
    let target = config::resolve_path(root, &raw_path);
    config::check_index_path(&target, root)?;
    let metadata = fs::metadata(&target).map_err(|error| {
        format!(
            "path does not exist or is inaccessible: {} ({error})",
            target.display()
        )
    })?;
    if metadata.is_file() {
        if metadata.len() > config::DEFAULT_MAX_INDEX_FILE_BYTES {
            return Err(format!(
                "file is too large ({} bytes; max {})",
                metadata.len(),
                config::DEFAULT_MAX_INDEX_FILE_BYTES
            ));
        }
        let bytes = fs::read(&target)
            .map_err(|error| format!("cannot read {}: {error}", target.display()))?;
        let text = String::from_utf8(bytes)
            .map_err(|_| format!("file is not valid UTF-8: {}", target.display()))?;
        let default_label = target
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        let label = source_opt.unwrap_or(default_label);
        let relative = config::workspace_relative(&target, root);
        let indexed = if target
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            store.index_json(&label, "file", &relative, &text)?
        } else {
            store.index_content(&label, "file", &relative, &text)?
        };
        record_metric(store, "bytes_indexed", indexed.bytes as i64);
        let out = format!(
            "Indexed {} sections ({} with code) from: {}\nUse ctx_search(queries: [\"...\"]) to query this content. Use source: \"{}\" to scope results.",
            indexed.total_chunks, indexed.code_chunks, indexed.label, indexed.label
        );
        return Ok(ToolResult::ok(out).with_details(json!({
            "source": indexed.label,
            "chunks": indexed.total_chunks,
            "bytes": indexed.bytes,
        })));
    }
    if !metadata.is_dir() {
        return Err(format!(
            "path is neither a file nor a directory: {}",
            target.display()
        ));
    }

    let include = string_list(params, "include")?.unwrap_or_default();
    let exclude = string_list(params, "exclude")?.unwrap_or_default();
    let max_depth = opt_u64(params, "maxDepth")?
        .unwrap_or(config::DEFAULT_MAX_INDEX_DEPTH as u64)
        .min(20) as usize;
    let max_files = opt_u64(params, "maxFiles")?
        .unwrap_or(config::DEFAULT_MAX_INDEX_FILES as u64)
        .clamp(1, 1000) as usize;
    let follow_symlinks = opt_bool(params, "followSymlinks")?.unwrap_or(false);
    let respect_gitignore = opt_bool(params, "respectGitignore")?.unwrap_or(true);
    let extensions: Vec<String> = match string_list(params, "extensions")? {
        Some(list) if !list.is_empty() => list
            .into_iter()
            .map(|ext| {
                let lower = ext.to_ascii_lowercase();
                if lower.starts_with('.') {
                    lower
                } else {
                    format!(".{lower}")
                }
            })
            .collect(),
        _ => config::DEFAULT_INDEX_EXTENSIONS
            .iter()
            .map(|ext| (*ext).to_string())
            .collect(),
    };
    let root_canonical = fs::canonicalize(&target).unwrap_or_else(|_| target.clone());
    let mut excludes = exclude;
    if respect_gitignore {
        if let Ok(text) = fs::read_to_string(root_canonical.join(".gitignore")) {
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
                    continue;
                }
                excludes.push(
                    line.trim_start_matches('/')
                        .trim_end_matches('/')
                        .to_string(),
                );
            }
        }
    }

    let mut files: Vec<PathBuf> = Vec::new();
    let mut visited: HashSet<PathBuf> = HashSet::new();
    visited.insert(root_canonical.clone());
    let mut capped = false;
    let mut total_seen = 0usize;
    walk_directory(
        &root_canonical,
        &root_canonical,
        0,
        max_depth,
        max_files,
        &include,
        &excludes,
        &extensions,
        follow_symlinks,
        &mut files,
        &mut visited,
        &mut capped,
        &mut total_seen,
        cancel,
    )?;

    let base_label = source_opt.unwrap_or_else(|| {
        target
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "dir".into())
    });
    let mut files_indexed = 0usize;
    let mut total_chunks = 0usize;
    let mut total_bytes = 0usize;
    let mut skipped_denied = 0usize;
    let mut skipped_too_large = 0usize;
    let mut skipped_non_utf8 = 0usize;
    let mut skipped_budget = 0usize;
    let mut skipped_unreadable = 0usize;
    for file in files {
        if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            return Err("ctx_index cancelled".into());
        }
        if config::check_index_path(&file, &root_canonical).is_err() {
            skipped_denied += 1;
            continue;
        }
        let Ok(metadata) = fs::metadata(&file) else {
            skipped_unreadable += 1;
            continue;
        };
        if metadata.len() > config::DEFAULT_MAX_INDEX_FILE_BYTES {
            skipped_too_large += 1;
            continue;
        }
        if total_bytes + metadata.len() as usize > config::DEFAULT_MAX_INDEX_TOTAL_BYTES as usize {
            skipped_budget += 1;
            capped = true;
            continue;
        }
        let Ok(bytes) = fs::read(&file) else {
            skipped_unreadable += 1;
            continue;
        };
        let Ok(text) = String::from_utf8(bytes) else {
            skipped_non_utf8 += 1;
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        let relative = config::workspace_relative(&file, &root_canonical);
        let label = format!("{}:{}", base_label, relative);
        let indexed = if file
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            store.index_json(&label, "file", &relative, &text)
        } else {
            store.index_content(&label, "file", &relative, &text)
        }?;
        total_bytes += indexed.bytes;
        total_chunks += indexed.total_chunks;
        files_indexed += 1;
    }
    record_metric(store, "bytes_indexed", total_bytes as i64);
    let mut notes = String::new();
    if capped {
        notes.push_str(&format!(
            " (capped: maxFiles={max_files}, totalSeen={total_seen})"
        ));
    }
    if skipped_too_large + skipped_denied + skipped_non_utf8 + skipped_budget + skipped_unreadable
        > 0
    {
        notes.push_str(&format!(
            "\nSkipped: {} too large, {} denied, {} non-UTF8, {} budget, {} unreadable",
            skipped_too_large, skipped_denied, skipped_non_utf8, skipped_budget, skipped_unreadable
        ));
    }
    let text = format!(
        "Indexed {} file{} ({} sections) from directory: {}{}\nUse ctx_search(queries: [\"...\"]) to query this content. Use source: \"{}\" to scope results.",
        files_indexed,
        if files_indexed == 1 { "" } else { "s" },
        total_chunks,
        base_label,
        notes,
        base_label
    );
    Ok(ToolResult::ok(text).with_details(json!({
        "filesIndexed": files_indexed,
        "chunks": total_chunks,
        "bytes": total_bytes,
        "capped": capped,
        "skippedDenied": skipped_denied,
        "skippedTooLarge": skipped_too_large,
        "skippedNonUtf8": skipped_non_utf8,
    })))
}

#[allow(clippy::too_many_arguments)]
fn walk_directory(
    root: &Path,
    dir: &Path,
    depth: usize,
    max_depth: usize,
    max_files: usize,
    include: &[String],
    exclude: &[String],
    extensions: &[String],
    follow_symlinks: bool,
    out: &mut Vec<PathBuf>,
    visited: &mut HashSet<PathBuf>,
    capped: &mut bool,
    total_seen: &mut usize,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    if *capped || depth > max_depth {
        return Ok(());
    }
    if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return Err("ctx_index cancelled".into());
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return Ok(()),
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        if *capped {
            break;
        }
        if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            return Err("ctx_index cancelled".into());
        }
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let symlink_meta = fs::symlink_metadata(&path).ok();
        let is_symlink = symlink_meta
            .as_ref()
            .is_some_and(|meta| meta.file_type().is_symlink());
        if is_symlink && !follow_symlinks {
            continue;
        }
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if is_symlink && follow_symlinks {
            let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if !canonical.starts_with(root) {
                continue;
            }
        }
        let relative = config::workspace_relative(&path, root);
        if metadata.is_dir() {
            if config::DEFAULT_IGNORED_DIRS.contains(&file_name.as_str()) {
                continue;
            }
            if matches_any(&relative, exclude) || matches_any(&file_name, exclude) {
                continue;
            }
            let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if !config::canonical_project_root(&canonical).starts_with(root) {
                // Symlink escape: do not walk outside the indexed root.
                continue;
            }
            if !visited.insert(canonical.clone()) {
                continue;
            }
            walk_directory(
                root,
                &canonical,
                depth + 1,
                max_depth,
                max_files,
                include,
                exclude,
                extensions,
                follow_symlinks,
                out,
                visited,
                capped,
                total_seen,
                cancel,
            )?;
            continue;
        }
        if !metadata.is_file() {
            continue;
        }
        if matches_any(&relative, exclude) || matches_any(&file_name, exclude) {
            continue;
        }
        if !include.is_empty()
            && !matches_any(&relative, include)
            && !matches_any(&file_name, include)
        {
            continue;
        }
        let extension = path
            .extension()
            .and_then(|value| value.to_str())
            .map(|value| format!(".{}", value.to_ascii_lowercase()));
        if !extension.is_some_and(|ext| extensions.contains(&ext)) {
            continue;
        }
        *total_seen += 1;
        if out.len() >= max_files {
            *capped = true;
            break;
        }
        out.push(path);
    }
    Ok(())
}

// ── ctx_search ──────────────────────────────────────────────────────────────

fn ctx_search(_root: &Path, store: &Store, params: &Value) -> Result<ToolResult, String> {
    let queries = string_list(params, "queries")?
        .ok_or_else(|| "`queries` is required (a non-empty array of search strings)".to_string())?;
    if queries.is_empty() {
        return Ok(ToolResult::err(
            "Error: provide `queries` — a non-empty array of non-blank search strings, e.g. ctx_search(queries: [\"root cause\"]).",
        ));
    }
    if queries.len() > 8 {
        return Err("`queries` supports at most 8 entries".into());
    }
    for query in &queries {
        if query.trim().is_empty() || query.len() > MAX_QUERY_BYTES {
            return Ok(ToolResult::err(format!(
                "Error: each query must be non-blank and at most {MAX_QUERY_BYTES} bytes."
            )));
        }
    }
    let limit = opt_u64(params, "limit")?.unwrap_or(2).clamp(1, 2) as usize;
    let source = opt_string(params, "source")?.filter(|value| !value.trim().is_empty());
    let content_type = opt_string(params, "contentType")?;
    let content_type = match content_type.as_deref() {
        None => None,
        Some("code") => Some("code"),
        Some("prose") => Some("prose"),
        Some(other) => {
            return Err(format!(
                "`contentType` must be 'code' or 'prose', got '{other}'"
            ))
        }
    };
    let sort = match opt_string(params, "sort")?.as_deref() {
        None | Some("relevance") => SortMode::Relevance,
        Some("timeline") => SortMode::Timeline,
        Some(other) => {
            return Err(format!(
                "`sort` must be 'relevance' or 'timeline', got '{other}'"
            ))
        }
    };
    let stats = store.stats()?;
    if stats.chunks == 0 && sort != SortMode::Timeline {
        return Ok(ToolResult::err(
            "Knowledge base is empty — no content has been indexed yet.\n\n\
ctx_search is a follow-up tool that queries previously indexed content. To gather and index content first, use:\n  • ctx_batch_execute(commands, queries) — run commands, auto-index output, and search in one call\n  • ctx_fetch_and_index(url) — fetch a URL, index it, then search with ctx_search\n  • ctx_index(content, source) — manually index text content\n\nAfter indexing, ctx_search becomes available for follow-up queries.",
        ));
    }
    let mut sections: Vec<String> = Vec::new();
    let mut total_size = 0usize;
    let mut total_hits = 0usize;
    for query in &queries {
        if total_size > MAX_SEARCH_OUTPUT {
            sections.push(format!(
                "## {query}\n(output cap reached — use ctx_search(queries: [\"{query}\"]) for details)\n"
            ));
            continue;
        }
        let results = store.search(query, limit, source.as_deref(), content_type, sort, None)?;
        sections.push(format!("## {query}"));
        sections.push(String::new());
        if results.is_empty() {
            sections.push("No matching sections found.".into());
            sections.push(String::new());
            continue;
        }
        for result in &results {
            total_hits += 1;
            let block = format_hit(query, result, 1500);
            if total_size + block.len() > MAX_SEARCH_OUTPUT {
                sections.push("(output cap reached — more matches omitted)".into());
                total_size = MAX_SEARCH_OUTPUT + 1;
                break;
            }
            total_size += block.len();
            sections.push(block);
        }
        if !sections.last().is_some_and(|last| last.is_empty()) {
            sections.push(String::new());
        }
    }
    let text = sections.join("\n");
    let bytes = text.len();
    record_metric(store, "bytes_returned", bytes as i64);
    Ok(ToolResult::ok(text).with_details(json!({
        "queries": queries.len(),
        "hits": total_hits,
        "bytes": bytes,
    })))
}

fn format_hit(query: &str, result: &SearchResult, max_chars: usize) -> String {
    let tokens = query_tokens(query);
    let snippet = extract_snippet(&result.content, &tokens, max_chars);
    format!(
        "### {}\nsource: {} ({})\n{}\n",
        result.title, result.label, result.content_type, snippet
    )
}

// ── ctx_fetch_and_index ─────────────────────────────────────────────────────

#[derive(Clone)]
struct FetchRequest {
    url: String,
    source: Option<String>,
}

enum FetchOutcome {
    Cached {
        label: String,
        chunks: usize,
        age_ms: i64,
        ttl_ms: i64,
    },
    Fetched {
        label: String,
        chunks: usize,
        bytes: usize,
        preview: String,
    },
    Error {
        url: String,
        error: String,
    },
}

fn format_age(age_ms: i64) -> String {
    let minutes = age_ms / 60_000;
    if minutes >= 60 {
        format!("{}h ago", minutes / 60)
    } else if minutes > 0 {
        format!("{minutes}m ago")
    } else {
        "just now".into()
    }
}

fn format_ttl(ttl_ms: i64) -> String {
    if ttl_ms == 0 {
        return "0ms".into();
    }
    if ttl_ms % 86_400_000 == 0 {
        return format!("{}d", ttl_ms / 86_400_000);
    }
    if ttl_ms % 3_600_000 == 0 {
        return format!("{}h", ttl_ms / 3_600_000);
    }
    if ttl_ms % 60_000 == 0 {
        return format!("{}m", ttl_ms / 60_000);
    }
    format!("{ttl_ms}ms")
}

fn fetch_storage_label(source: Option<&str>, url: &str) -> String {
    match source.map(str::trim).filter(|value| !value.is_empty()) {
        Some(source) => truncate_bytes(&format!("{source} @ {url}"), 300),
        None => truncate_bytes(url, 300),
    }
}

fn ctx_fetch_and_index(
    root: &Path,
    store: &Store,
    params: &Value,
    cancel: Option<&AtomicBool>,
) -> Result<ToolResult, String> {
    let mut requests: Vec<FetchRequest> = Vec::new();
    if let Some(items) = params.get("requests") {
        let parsed_items: Vec<Value> = match items {
            Value::Array(items) => items.clone(),
            Value::String(text) => {
                let value: Value = serde_json::from_str(text.trim()).map_err(|_| {
                    "`requests` must be an array of {url, source?} objects".to_string()
                })?;
                value
                    .as_array()
                    .cloned()
                    .ok_or_else(|| "`requests` must be an array".to_string())?
            }
            _ => return Err("`requests` must be an array".into()),
        };
        if parsed_items.is_empty() {
            return Ok(ToolResult::err(
                "Error: ctx_fetch_and_index needs at least one input — `url` (single) or `requests: [{url, source?}, ...]` (batch).",
            ));
        }
        if parsed_items.len() > 8 {
            return Err("`requests` supports at most 8 URLs".into());
        }
        for item in parsed_items {
            let object = item
                .as_object()
                .ok_or_else(|| "each `requests` entry must be an object".to_string())?;
            let url = object
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "each `requests` entry needs a non-empty `url`".to_string())?;
            let source = object
                .get("source")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            if let Some(source) = &source {
                validate_source(source)?;
            }
            requests.push(FetchRequest {
                url: url.to_string(),
                source,
            });
        }
    } else if let Some(url) = opt_string(params, "url")? {
        if url.trim().is_empty() {
            return Err("`url` must not be empty".into());
        }
        let source = opt_string(params, "source")?;
        if let Some(source) = &source {
            validate_source(source)?;
        }
        requests.push(FetchRequest {
            url: url.trim().to_string(),
            source: source
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty()),
        });
    } else {
        return Ok(ToolResult::err(
            "Error: ctx_fetch_and_index needs at least one input — `url` (single) or `requests: [{url, source?}, ...]` (batch).",
        ));
    }
    let is_legacy_single = requests.len() == 1 && params.get("requests").is_none();
    let force = opt_bool(params, "force")?.unwrap_or(false);
    let ttl_ms = opt_u64(params, "ttl")?
        .map(|value| value.min(i64::MAX as u64) as i64)
        .unwrap_or(FETCH_TTL_MS)
        .max(0);
    let concurrency = opt_u64(params, "concurrency")?.unwrap_or(1).clamp(1, 8) as usize;
    let now = now_ms();

    // 1. Cache checks + validation happen on the store thread.
    #[derive(Clone)]
    struct PendingFetch {
        index: usize,
        request: FetchRequest,
    }
    let mut pending: Vec<PendingFetch> = Vec::new();
    let mut outcomes: Vec<Option<FetchOutcome>> = (0..requests.len()).map(|_| None).collect();
    for (index, request) in requests.iter().enumerate() {
        if let Err(error) = fetch::validate_url(&request.url) {
            outcomes[index] = Some(FetchOutcome::Error {
                url: request.url.clone(),
                error,
            });
            continue;
        }
        let cache_key = format!(
            "{}\u{0}{}",
            request.source.as_deref().unwrap_or(""),
            request.url
        );
        if !force && ttl_ms != 0 {
            if let Ok(Some((label, fetched_at, _bytes))) = store.fetch_cache_get(&cache_key) {
                let age = now.saturating_sub(fetched_at);
                if age < ttl_ms {
                    let source_chunks = store.source_chunks_for_label(&label);
                    record_metric(store, "cache_hits", 1);
                    record_metric(store, "cache_bytes_saved", source_chunks as i64 * 1600);
                    outcomes[index] = Some(FetchOutcome::Cached {
                        label,
                        chunks: source_chunks,
                        age_ms: age,
                        ttl_ms,
                    });
                    continue;
                }
            }
        }
        let _ = cache_key;
        pending.push(PendingFetch {
            index,
            request: request.clone(),
        });
    }

    // 2. Fetch pending URLs concurrently.
    let fetched_results: Vec<(usize, Result<fetch::Fetched, String>)> = if pending.len() <= 1 {
        pending
            .iter()
            .map(|item| (item.index, fetch::fetch(&item.request.url)))
            .collect()
    } else {
        let queue: std::sync::Mutex<Vec<&PendingFetch>> =
            std::sync::Mutex::new(pending.iter().collect());
        let collected: std::sync::Mutex<Vec<(usize, Result<fetch::Fetched, String>)>> =
            std::sync::Mutex::new(Vec::new());
        let workers = concurrency.min(pending.len());
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| loop {
                    if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                        break;
                    }
                    let next = {
                        let mut guard = queue
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        guard.pop().cloned()
                    };
                    let Some(item) = next else { break };
                    let outcome = fetch::fetch(&item.request.url);
                    collected
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push((item.index, outcome));
                });
            }
        });
        collected.into_inner().unwrap_or_default()
    };

    if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return Err("fetch cancelled".into());
    }

    // 3. Serial index drain.
    for (index, result) in fetched_results {
        if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            return Err("fetch cancelled".into());
        }
        let request = &requests[index];
        match result {
            Ok(fetched) => {
                let label = fetch_storage_label(request.source.as_deref(), &request.url);
                let indexed = if fetched.kind == "json" {
                    store.index_json(&label, "url", &fetched.final_url, &fetched.text)
                } else {
                    store.index_content(&label, "url", &fetched.final_url, &fetched.text)
                };
                match indexed {
                    Ok(indexed) => {
                        record_metric(store, "bytes_indexed", indexed.bytes as i64);
                        record_metric(store, "fetch_misses", 1);
                        let cache_key = format!(
                            "{}\u{0}{}",
                            request.source.as_deref().unwrap_or(""),
                            request.url
                        );
                        let _ = store.fetch_cache_put(&cache_key, &label, indexed.bytes);
                        let preview = if fetched.text.chars().count() > FETCH_PREVIEW_LIMIT {
                            format!(
                                "{}\n\n…[truncated — use ctx_search() for full content]",
                                truncate_chars(&fetched.text, FETCH_PREVIEW_LIMIT)
                            )
                        } else {
                            fetched.text.clone()
                        };
                        outcomes[index] = Some(FetchOutcome::Fetched {
                            label,
                            chunks: indexed.total_chunks,
                            bytes: fetched.bytes.max(indexed.bytes),
                            preview,
                        });
                    }
                    Err(error) => {
                        outcomes[index] = Some(FetchOutcome::Error {
                            url: request.url.clone(),
                            error,
                        });
                    }
                }
            }
            Err(error) => {
                outcomes[index] = Some(FetchOutcome::Error {
                    url: request.url.clone(),
                    error,
                });
            }
        }
    }

    let outcomes: Vec<FetchOutcome> = outcomes
        .into_iter()
        .map(|item| {
            item.unwrap_or(FetchOutcome::Error {
                url: String::new(),
                error: "fetch was cancelled".into(),
            })
        })
        .collect();
    let _ = root;

    if is_legacy_single {
        return Ok(render_single_fetch(&outcomes[0], store));
    }
    let mut lines = vec!["".to_string()];
    let mut total_sections = 0usize;
    let mut total_bytes = 0usize;
    let mut cached_count = 0usize;
    let mut fetched_count = 0usize;
    let mut error_count = 0usize;
    let mut snippets: Vec<String> = Vec::new();
    for outcome in &outcomes {
        match outcome {
            FetchOutcome::Cached {
                label,
                chunks,
                age_ms,
                ttl_ms,
            } => {
                cached_count += 1;
                lines.push(format!(
                    "- [cache] {} — {} sections ({}, TTL: {})",
                    label,
                    chunks,
                    format_age(*age_ms),
                    format_ttl(*ttl_ms)
                ));
            }
            FetchOutcome::Fetched {
                label,
                chunks,
                bytes,
                preview,
                ..
            } => {
                fetched_count += 1;
                total_sections += chunks;
                total_bytes += bytes;
                lines.push(format!(
                    "- [new]   {} — {} sections ({})",
                    label,
                    chunks,
                    format_kb(*bytes)
                ));
                let snippet = if preview.chars().count() > 384 {
                    format!("{}…", truncate_chars(preview, 384))
                } else {
                    preview.clone()
                };
                snippets.push(format!("### {label}\n\n{snippet}"));
            }
            FetchOutcome::Error { url, error } => {
                error_count += 1;
                lines.push(format!("- [err]   {url}: {error}"));
            }
        }
    }
    let header = format!(
        "fetched {} c={}. ok={} cache={} err={}. {} sections {}.",
        requests.len(),
        concurrency,
        fetched_count,
        cached_count,
        error_count,
        total_sections,
        format_kb(total_bytes)
    );
    let mut text_parts = vec![header, lines.join("\n")];
    text_parts.push("ctx_search(queries: [...], source: \"<label>\") for full content.".into());
    if !snippets.is_empty() {
        text_parts.push("---".into());
        text_parts.extend(snippets);
    }
    let result = if error_count == requests.len() {
        ToolResult::err(text_parts.join("\n\n"))
    } else {
        ToolResult::ok(text_parts.join("\n\n"))
    };
    Ok(result.with_details(json!({
        "fetched": fetched_count,
        "cached": cached_count,
        "errors": error_count,
        "sections": total_sections,
        "bytes": total_bytes,
    })))
}

fn render_single_fetch(outcome: &FetchOutcome, store: &Store) -> ToolResult {
    let _ = store;
    match outcome {
        FetchOutcome::Cached {
            label,
            chunks,
            age_ms,
            ttl_ms,
        } => {
            ToolResult::ok(format!(
                "Cached: **{}** — {} sections, indexed {} (fresh, TTL: {}).\nTo refresh: call ctx_fetch_and_index again with `force: true`.\n\nYou MUST call ctx_search() to answer questions about this content — this cached response contains no content.\nUse: ctx_search(queries: [...], source: \"{}\")",
                label,
                chunks,
                format_age(*age_ms),
                format_ttl(*ttl_ms),
                label
            ))
        }
        FetchOutcome::Fetched {
            label,
            chunks,
            bytes,
            preview,
            ..
        } => ToolResult::ok(format!(
            "Fetched and indexed **{} sections** ({:.1}KB) from: {}\nFull content indexed in sandbox — use ctx_search(queries: [...], source: \"{}\") for specific lookups.\n\n---\n\n{}",
            chunks,
            *bytes as f64 / 1024.0,
            label,
            label,
            preview
        )),
        FetchOutcome::Error { url, error } => ToolResult::err(format!(
            "Failed to fetch {url}: {error}"
        )),
    }
}

// ── ctx_stats / ctx_doctor / ctx_purge / ctx_upgrade / ctx_insight ──────────

fn metric_lines(store: &Store) -> String {
    let metrics = store.metrics();
    let mut keys: Vec<&String> = metrics.keys().collect();
    keys.sort();
    let calls: Vec<String> = keys
        .iter()
        .filter(|key| key.starts_with("calls."))
        .map(|key| format!("  {}: {}", key, metrics[*key]))
        .collect();
    let others: Vec<String> = keys
        .iter()
        .filter(|key| !key.starts_with("calls."))
        .map(|key| format!("  {}: {}", key, metrics[*key]))
        .collect();
    let mut lines = Vec::new();
    if !calls.is_empty() {
        lines.push("Tool calls:".to_string());
        lines.extend(calls);
    }
    if !others.is_empty() {
        lines.push("Meters:".to_string());
        lines.extend(others);
    }
    if lines.is_empty() {
        lines.push("(no metrics recorded yet)".into());
    }
    lines.join("\n")
}

fn savings_text(store: &Store) -> String {
    let metrics = store.metrics();
    let sandboxed = *metrics.get("bytes_sandboxed").unwrap_or(&0);
    let indexed = *metrics.get("bytes_indexed").unwrap_or(&0);
    let returned = *metrics.get("bytes_returned").unwrap_or(&0);
    let kept = sandboxed + indexed;
    let total = kept + returned;
    let ratio = if total > 0 {
        (kept as f64 / total as f64) * 100.0
    } else {
        0.0
    };
    format!(
        "Bytes sandboxed: {} · indexed: {} · returned: {} · kept out of context: {} ({:.1}%)",
        format_kb(sandboxed.max(0) as usize),
        format_kb(indexed.max(0) as usize),
        format_kb(returned.max(0) as usize),
        format_kb(kept.max(0) as usize),
        ratio
    )
}

fn stats_report(root: &Path, store: &Store) -> String {
    let stats: StoreStats = store.stats().unwrap_or_default();
    let path = Store::path(root);
    let mut lines = vec![
        format!("Context Mode stats (rpi-context-mode {VERSION})"),
        format!(
            "Store: {} ({})",
            path.display(),
            format_kb(store.db_size() as usize)
        ),
        format!(
            "Index: {} sources, {} chunks ({} code), {} indexed",
            stats.sources,
            stats.chunks,
            stats.code_chunks,
            format_kb(stats.bytes as usize)
        ),
    ];
    let sources = store.sources_summary(15);
    if !sources.is_empty() {
        lines.push("Sources:".into());
        for (label, chunks, bytes) in sources {
            lines.push(format!(
                "  - {} ({} chunks, {})",
                label,
                chunks,
                format_kb(bytes.max(0) as usize)
            ));
        }
    }
    lines.push(metric_lines(store));
    lines.push(savings_text(store));
    lines.join("\n")
}

fn ctx_stats(root: &Path, store: &Store) -> ToolResult {
    let text = stats_report(root, store);
    let stats = store.stats().unwrap_or_default();
    ToolResult::ok(text).with_details(json!({
        "sources": stats.sources,
        "chunks": stats.chunks,
        "codeChunks": stats.code_chunks,
        "bytes": stats.bytes,
        "store": Store::path(root).to_string_lossy(),
    }))
}

fn doctor(root: &Path, store_path: &Path) -> ToolResult {
    let mut lines = vec![
        format!("context-mode doctor (rpi-context-mode {VERSION})"),
        String::new(),
    ];
    let available = exec::detect_runtimes();
    let available_names: Vec<&str> = available
        .iter()
        .filter(|(_, ok)| *ok)
        .map(|(language, _)| *language)
        .collect();
    let missing: Vec<&str> = available
        .iter()
        .filter(|(_, ok)| !*ok)
        .map(|(language, _)| *language)
        .collect();
    lines.push(format!(
        "[OK] Runtimes: {}/{} — {}",
        available_names.len(),
        available.len(),
        available_names.join(", ")
    ));
    if !missing.is_empty() {
        lines.push(format!("[WARN] Missing runtimes: {}", missing.join(", ")));
    }

    // FTS5 self-test on an in-memory database.
    let fts_ok = (|| -> Result<(), String> {
        let conn = rusqlite::Connection::open_in_memory().map_err(|error| error.to_string())?;
        conn.execute_batch(
            "CREATE VIRTUAL TABLE fts_test USING fts5(content);
             INSERT INTO fts_test(content) VALUES ('hello context mode');
             SELECT * FROM fts_test WHERE fts_test MATCH 'context';",
        )
        .map_err(|error| error.to_string())?;
        Ok(())
    })();
    match fts_ok {
        Ok(()) => lines.push("[OK] FTS5 / SQLite: PASS — bundled SQLite works".into()),
        Err(error) => lines.push(format!("[FAIL] FTS5 / SQLite: FAIL — {error}")),
    }

    let state = config::state_dir();
    match config::ensure_parent(store_path) {
        Ok(()) => lines.push(format!("[OK] Storage: {}", store_path.display())),
        Err(error) => lines.push(format!("[FAIL] Storage: {error}")),
    }
    lines.push(format!(
        "[OK] State dir: {} (override RPI_CONTEXT_MODE_DIR)",
        state.display()
    ));

    match Store::open(root) {
        Ok(store) => {
            let stats = store.stats().unwrap_or_default();
            lines.push(format!(
                "[OK] Store self-test: PASS — {} sources, {} chunks",
                stats.sources, stats.chunks
            ));
        }
        Err(error) => lines.push(format!("[FAIL] Store self-test: FAIL — {error}")),
    }

    // Shell execution self-test.
    let shell_test = exec::execute(
        &ExecRequest {
            language: "shell".into(),
            code: "echo ok".into(),
            timeout_ms: 5000,
            background: false,
            cwd: None,
            project_root: root.to_path_buf(),
        },
        None,
    );
    match shell_test {
        Ok(result) if result.exit_code == 0 && result.stdout.trim() == "ok" => {
            lines.push("[OK] Server test: PASS — shell execution works".into())
        }
        Ok(result) => lines.push(format!(
            "[FAIL] Server test: FAIL — exit {} ({})",
            result.exit_code,
            result.stderr.trim()
        )),
        Err(error) => lines.push(format!("[FAIL] Server test: FAIL — {error}")),
    }

    let strict = matches!(
        std::env::var("RPI_CONTEXT_MODE_STRICT_FETCH").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    );
    lines.push(format!(
        "[OK] Fetch SSRF policy: {} (RPI_CONTEXT_MODE_STRICT_FETCH={})",
        if strict { "strict" } else { "default" },
        if strict { "1" } else { "0" }
    ));
    let sensitive = config::allow_sensitive_paths();
    lines.push(format!(
        "[WARN] Sensitive-path guard: {}",
        if sensitive { "OVERRIDDEN" } else { "enabled" }
    ));
    lines.push(format!("[OK] Plugin ABI: rpi-plugin-sdk {}", "0.31.0"));
    ToolResult::ok(lines.join("\n")).with_details(json!({
        "runtimes": available
            .iter()
            .map(|(language, ok)| json!({"language": language, "available": ok}))
            .collect::<Vec<_>>(),
        "store": store_path.to_string_lossy(),
    }))
}

fn ctx_purge(root: &Path, store: &Store, params: &Value) -> Result<ToolResult, String> {
    let confirm = opt_bool(params, "confirm")?.unwrap_or(false);
    if !confirm {
        return Ok(ToolResult::ok(
            "Purge cancelled. Pass confirm: true to proceed.",
        ));
    }
    let source = opt_string(params, "source")?.filter(|value| !value.trim().is_empty());
    let scope = opt_string(params, "scope")?;
    let project_scope = match scope.as_deref() {
        None => false,
        Some("project") => true,
        Some(other) => {
            return Err(format!(
                "unsupported purge scope `{other}` (supported: project, or omit with source)"
            ))
        }
    };
    if source.is_some() && project_scope {
        return Ok(ToolResult::err(
            "Ambiguous purge: `source` cannot be combined with `scope: \"project\"`.",
        ));
    }
    if source.is_none() && !project_scope {
        // Bare {confirm: true} maps to a project wipe for compatibility.
        let removed = store.purge_all()?;
        record_metric(store, "purges", 1);
        return Ok(ToolResult::ok(format!(
            "Purged project knowledge base ({removed} sources), all metrics reset. Store: {} (call ctx_search to re-index).",
            Store::path(root).display()
        )));
    }
    if let Some(source) = source {
        let removed = store.purge_source(&source)?;
        record_metric(store, "purges", 1);
        let text = format!(
            "Purged sources matching \"{source}\": {removed} source(s) removed. Other sources and stats preserved."
        );
        return Ok(ToolResult::ok(text).with_details(json!({"removed": removed, "source": source})));
    }
    let removed = store.purge_all()?;
    record_metric(store, "purges", 1);
    Ok(ToolResult::ok(format!(
        "Purged: knowledge base and metrics wiped ({removed} sources removed). Store: {}",
        Store::path(root).display()
    )))
}

fn ctx_upgrade() -> ToolResult {
    let text = [
        "## ctx-upgrade",
        "",
        "rpi-context-mode is a native Rust extension distributed through GitHub Releases.",
        "",
        "Update with one of:",
        "",
        "```sh",
        "rpi extension update rpi-context-mode",
        "# or reinstall from GitHub:",
        "rpi install rpi-context-mode --github sternelee/rpi-context-mode",
        "```",
        "",
        "Restart or reload the rpi session after upgrading so the new cdylib is loaded.",
        "This tool does not run network requests or modify the installation itself.",
    ]
    .join("\n");
    ToolResult::ok(text)
}

fn ctx_insight(root: &Path, store: &Store) -> ToolResult {
    let stats = store.stats().unwrap_or_default();
    let metrics = store.metrics();
    let mut by_tool: Vec<(&String, &i64)> = metrics
        .iter()
        .filter(|(key, _)| key.starts_with("calls."))
        .collect();
    by_tool.sort_by(|a, b| b.1.cmp(a.1));
    let mut lines = vec![
        format!("Context Mode insight (rpi-context-mode {VERSION})"),
        format!(
            "Store: {} ({})",
            Store::path(root).display(),
            format_kb(store.db_size() as usize)
        ),
        format!(
            "Index: {} sources · {} chunks ({} code) · {}",
            stats.sources,
            stats.chunks,
            stats.code_chunks,
            format_kb(stats.bytes as usize)
        ),
        savings_text(store),
        String::new(),
        "Tool usage:".into(),
    ];
    if by_tool.is_empty() {
        lines.push("  (no calls recorded yet)".into());
    } else {
        for (key, value) in by_tool.into_iter().take(12) {
            lines.push(format!(
                "  {}: {}",
                key.strip_prefix("calls.").unwrap_or(key),
                value
            ));
        }
    }
    let sources = store.sources_summary(10);
    if !sources.is_empty() {
        lines.push(String::new());
        lines.push("Largest / recent sources:".into());
        for (label, chunks, bytes) in sources {
            lines.push(format!(
                "  - {} — {} chunks, {}",
                label,
                chunks,
                format_kb(bytes.max(0) as usize)
            ));
        }
    }
    lines.push(String::new());
    lines.push("This is a local report; no hosted dashboard URL is opened.".into());
    ToolResult::ok(lines.join("\n")).with_details(json!({
        "sources": stats.sources,
        "chunks": stats.chunks,
        "metrics": metrics,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        root: PathBuf,
        db: PathBuf,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "rpi-context-mode-ops-{tag}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let db = config::store_path(&root);
            let _ = fs::remove_file(&db);
            Self { root, db }
        }
        fn params(&self, value: Value) -> Value {
            let mut object = value.as_object().cloned().unwrap_or_default();
            object.insert(
                rpi_plugin_sdk::HOST_CONTEXT_KEY.into(),
                json!({"cwd": self.root.to_string_lossy()}),
            );
            Value::Object(object)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
            let _ = fs::remove_file(&self.db);
            let _ = fs::remove_file(format!("{}-wal", self.db.display()));
            let _ = fs::remove_file(format!("{}-shm", self.db.display()));
        }
    }

    #[test]
    fn execute_echoes_and_returns_output() {
        let fixture = Fixture::new("exec");
        let root = fixture.root.clone();
        let store = Store::open_path(&fixture.db).unwrap();
        let result = dispatch(
            "ctx_execute",
            &fixture.params(json!({"language": "shell", "code": "echo hi-ctx"})),
            None,
        )
        .unwrap();
        assert!(!result.is_error, "{}", result.text);
        assert!(result.text.contains("hi-ctx"));
        assert!(result.text.contains("```sh"));
        drop(store);
        let _ = root;
    }

    #[test]
    fn index_and_search_workflow() {
        let fixture = Fixture::new("search");
        let result = dispatch(
            "ctx_index",
            &fixture.params(json!({"content": "# Auth\nOAuth token rotation.\n\n# Billing\nMonthly invoices.", "source": "docs"})),
            None,
        )
        .unwrap();
        assert!(!result.is_error, "{}", result.text);
        assert!(result.text.contains("Indexed 2 sections"));
        let result = dispatch(
            "ctx_search",
            &fixture.params(json!({"queries": ["oauth rotation"], "source": "docs"})),
            None,
        )
        .unwrap();
        assert!(!result.is_error, "{}", result.text);
        assert!(result.text.contains("OAuth"));
        assert!(result.text.contains("docs"));
    }

    #[test]
    fn search_on_empty_store_returns_guidance() {
        let fixture = Fixture::new("empty");
        let result = dispatch(
            "ctx_search",
            &fixture.params(json!({"queries": ["anything"]})),
            None,
        )
        .unwrap();
        assert!(result.is_error);
        assert!(result.text.contains("Knowledge base is empty"));
    }

    #[test]
    fn index_file_blocks_escape_and_sensitive_files() {
        let fixture = Fixture::new("contain");
        fs::write(fixture.root.join(".env"), "TOKEN=secret").unwrap();
        let result = dispatch("ctx_index", &fixture.params(json!({"path": ".env"})), None);
        assert!(result.is_err() || result.as_ref().unwrap().is_error);
        if let Err(error) = &result {
            assert!(error.contains("blocked"), "{error}");
        }
        let result = dispatch(
            "ctx_index",
            &fixture.params(json!({"path": "../outside.txt"})),
            None,
        );
        assert!(result.is_err() || result.unwrap().is_error);
    }

    #[test]
    fn index_directory_walks_bounded_files() {
        let fixture = Fixture::new("dir");
        fs::create_dir_all(fixture.root.join("docs")).unwrap();
        fs::write(fixture.root.join("docs/a.md"), "# A\nalpha body").unwrap();
        fs::write(fixture.root.join("docs/b.txt"), "beta body").unwrap();
        fs::write(fixture.root.join("docs/c.bin"), "ignored").unwrap();
        fs::write(fixture.root.join("docs/skip.rb"), "def skip; end").unwrap();
        let result = dispatch(
            "ctx_index",
            &fixture.params(json!({"path": "docs", "source": "project-docs"})),
            None,
        )
        .unwrap();
        assert!(!result.is_error, "{}", result.text);
        assert!(result.text.contains("Indexed 2 files"), "{}", result.text);
        let result = dispatch(
            "ctx_search",
            &fixture.params(json!({"queries": ["alpha"], "source": "project-docs"})),
            None,
        )
        .unwrap();
        assert!(result.text.contains("alpha"));
    }

    #[test]
    fn batch_execute_indexes_and_searches() {
        let fixture = Fixture::new("batch");
        let result = dispatch(
            "ctx_batch_execute",
            &fixture.params(json!({
                "commands": [
                    {"label": "one", "command": "echo 'alpha event'"},
                    {"label": "two", "command": "echo 'beta event'"}
                ],
                "queries": ["alpha"],
                "concurrency": 2
            })),
            None,
        )
        .unwrap();
        assert!(!result.is_error, "{}", result.text);
        assert!(result.text.contains("Executed 2 commands"));
        assert!(result.text.contains("alpha event"));
    }

    #[test]
    fn purge_requires_confirm_and_scope() {
        let fixture = Fixture::new("purge");
        dispatch(
            "ctx_index",
            &fixture.params(json!({"content": "hello", "source": "x"})),
            None,
        )
        .unwrap();
        let cancelled = dispatch(
            "ctx_purge",
            &fixture.params(json!({"confirm": false})),
            None,
        )
        .unwrap();
        assert!(cancelled.text.contains("cancelled"));
        let result = dispatch(
            "ctx_purge",
            &fixture.params(json!({"confirm": true, "source": "x"})),
            None,
        )
        .unwrap();
        assert!(result.text.contains("removed"));
    }

    #[test]
    fn doctor_reports_fts_and_basic_checks() {
        let fixture = Fixture::new("doctor");
        let result = dispatch("ctx_doctor", &fixture.params(json!({})), None).unwrap();
        assert!(
            result.text.contains("FTS5 / SQLite: PASS"),
            "{}",
            result.text
        );
        assert!(result.text.contains("Runtimes:"));
        assert!(result.text.contains("Plugin ABI"));
    }

    #[cfg(unix)]
    #[test]
    fn directory_walk_skips_symlink_files_escaping_root() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new("symlink");
        let outside = fixture.root.parent().unwrap().join(format!(
            "rpi-context-mode-outside-{}.txt",
            std::process::id()
        ));
        fs::write(&outside, "OUTSIDESECRET12345").unwrap();
        fs::create_dir_all(fixture.root.join("docs")).unwrap();
        fs::write(fixture.root.join("docs/inside.txt"), "inside token").unwrap();
        let _ = symlink(&outside, fixture.root.join("docs/escape.txt"));
        let result = dispatch(
            "ctx_index",
            &fixture.params(json!({
                "path": "docs",
                "source": "symlink-docs",
                "followSymlinks": true
            })),
            None,
        )
        .unwrap();
        assert!(!result.is_error, "{}", result.text);
        assert!(result.text.contains("Indexed 1 file"), "{}", result.text);
        let search = dispatch(
            "ctx_search",
            &fixture.params(json!({"queries": ["OUTSIDESECRET"]})),
            None,
        )
        .unwrap();
        assert!(
            !search.text.contains("OUTSIDE-SECRET-TOKEN"),
            "{}",
            search.text
        );
        let _ = fs::remove_file(outside);
    }

    #[test]
    fn batch_rejects_invalid_query_scope() {
        let fixture = Fixture::new("scope");
        let result = dispatch(
            "ctx_batch_execute",
            &fixture.params(json!({
                "commands": [{"label": "one", "command": "echo hi"}],
                "queries": ["hi"],
                "query_scope": "bogus"
            })),
            None,
        );
        assert!(result.is_err());
    }

    #[test]
    fn stats_and_insight_render() {
        let fixture = Fixture::new("stats");
        dispatch(
            "ctx_index",
            &fixture.params(json!({"content": "hello world", "source": "s"})),
            None,
        )
        .unwrap();
        let stats = dispatch("ctx_stats", &fixture.params(json!({})), None).unwrap();
        assert!(stats.text.contains("Context Mode stats"));
        let insight = dispatch("ctx_insight", &fixture.params(json!({})), None).unwrap();
        assert!(insight.text.contains("Context Mode insight"));
    }
}
