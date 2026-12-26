//! Tool catalog: model-facing descriptions, JSON schemas and prompt metadata.

use serde_json::{json, Value};

pub const ALL_TOOLS: &[&str] = &[
    "ctx_execute",
    "ctx_execute_file",
    "ctx_batch_execute",
    "ctx_index",
    "ctx_search",
    "ctx_fetch_and_index",
    "ctx_stats",
    "ctx_doctor",
    "ctx_upgrade",
    "ctx_purge",
    "ctx_insight",
];

pub fn is_known_tool(name: &str) -> bool {
    ALL_TOOLS.contains(&name)
}

pub fn description(name: &str) -> &'static str {
    match name {
        "ctx_execute" => {
            "Run one command or analyze data in a temporary sandbox directory; only printed findings enter the conversation.\n\n\
WHEN:\n  - Filter, count, parse, compare, or transform data\n  - Command output may be large or unpredictable (tests, logs, searches, APIs)\n  - Long-running process: set `background: true`\n\n\
WHEN NOT:\n  - Guaranteed-small results, persistent file mutations, or shell navigation: use native host tools\n\n\
RETURNS:\n  Executed source echo plus stdout/stderr, or indexed previews when large output is stored with `intent`. Unprinted input stays outside the conversation. The sandbox is a private temporary directory with a scrubbed environment, timeout, cancellation, and 4 MiB output cap — it is not a kernel sandbox and runs as the current user.\n\n\
EXAMPLE: ctx_execute(language: \"shell\", code: \"git log -10 --oneline\")"
        }
        "ctx_execute_file" => {
            "Analyze one local workspace file through the sandboxed `FILE_CONTENT` variable; only printed findings enter the conversation.\n\n\
WHEN:\n  - Summarize, filter, count, parse, or inspect a large or structured file\n  - Derived facts are needed without loading the complete file into conversation memory\n  - Large derived output should be indexed for later search; provide a specific `intent`\n\n\
WHEN NOT:\n  - Exact file contents are needed for an edit; use the native read tool\n  - One known line or small range can be returned directly\n\n\
RETURNS:\n  Printed output, or focused indexed previews when `intent` is set and output is large. `FILE_CONTENT` itself stays in the sandbox. The path must stay inside the project root and is checked against sensitive-file patterns. `FILE_CONTENT` is bound for JavaScript/TypeScript (`const FILE_CONTENT`), Python/Ruby/R (`FILE_CONTENT`), PHP/Perl (`$FILE_CONTENT`), Shell (`$FILE_CONTENT`) and Elixir (`file_content`); it is also set as an environment variable for files up to 8 KiB; other languages (for example Go or Rust) can read that environment variable for small files, while larger files only expose the language-level binding.\n\n\
EXAMPLE: ctx_execute_file(path: \"huge.log\", language: \"javascript\", code: \"const errors = FILE_CONTENT.split('\\\\n').filter(line => /ERROR|FATAL/.test(line)); console.log(errors.slice(-20).join('\\\\n'))\")"
        }
        "ctx_batch_execute" => {
            "Run related shell commands, index their outputs, and search them in one call.\n\n\
WHEN:\n  - Gather and search multiple command outputs, especially large or unpredictable output\n  - Independent I/O-bound commands: use `concurrency` above 1\n\n\
WHEN NOT:\n  - One command or custom-code analysis: use ctx_execute\n  - Shared state, heavy CPU, or strict ordering: keep `concurrency: 1`\n\n\
RETURNS:\n  Indexed sections and matches for every query. Raw output remains available through ctx_search with the batch source label. Up to 16 commands and 8 queries per call; outputs are capped at 4 MiB per command and bounded by timeout.\n\n\
EXAMPLE: ctx_batch_execute(commands: [{label: \"issues\", command: \"gh issue list --limit 100\"}, {label: \"prs\", command: \"gh pr list --limit 100\"}], queries: [\"routing regressions\", \"open blockers\"], concurrency: 2)"
        }
        "ctx_index" => {
            "Store local or inline reference material as searchable chunks for later ctx_search queries.\n\n\
Provide at least one input: `content` (inline text) or `path` (file/directory). Calls with neither are rejected; when both are supplied, `content` is indexed and `path` is ignored.\n\n\
WHEN:\n  - Retain documentation, API references, code examples, READMEs, or migration guides\n  - Index a local file or bounded directory without returning raw bytes\n  - Precise passages from the same material will be needed later\n\n\
WHEN NOT:\n  - The source is a URL; use ctx_fetch_and_index\n  - Data is ephemeral log/build output that only needs one analysis; use ctx_execute or ctx_execute_file\n\n\
RETURNS:\n  Chunk counts, source label, and a ctx_search call shape. Stored content is returned only through later focused searches. Files are bounded to 2 MiB each and 16 MiB per directory call; default directory walk allows 200 files, depth 5, and skips node_modules/.git/dist/build/.next/coverage/.venv/__pycache__/target. Sensitive paths (.env, keys, .ssh, .aws, credentials) are denied unless RPI_CONTEXT_MODE_ALLOW_SENSITIVE=1."
        }
        "ctx_search" => {
            "Search indexed content with batched queries in one call.\n\n\
WHEN:\n  - Material already exists from ctx_index, ctx_fetch_and_index, ctx_batch_execute, or auto-indexed large outputs\n  - Prior indexed decisions or documents are needed; use `sort: \"timeline\"` for chronological order\n  - Several related questions can share one `queries` array\n  - Results can be narrowed with a source label or content type\n\n\
WHEN NOT:\n  - The source has not been captured yet; gather or index it first\n  - One-off computation over raw data is needed; use ctx_execute or ctx_execute_file\n\n\
RETURNS:\n  Ranked excerpts for each query with source metadata, at most 2 excerpts per query, total output capped at 40 KiB. Uses FTS5 BM25 with OR and substring fallbacks; empty-store calls return guidance instead of results.\n\n\
EXAMPLE: ctx_search(queries: [\"root cause\", \"proposed fix\", \"test coverage\"], source: \"issue-683\")"
        }
        "ctx_fetch_and_index" => {
            "Fetch one or more HTTP(S) resources into the searchable index without returning raw pages.\n\n\
Provide at least one input: `url` (single) or `requests` (batch array). Calls with neither are rejected.\n\n\
WHEN:\n  - Documentation, changelogs, API references, specifications, JSON, or plain text from URLs is needed\n  - Several independent URLs can be fetched concurrently through `requests`\n  - Cached reuse or explicit refresh is wanted through `ttl` or `force`\n\n\
WHEN NOT:\n  - Content is already local; use ctx_index\n  - The page requires JavaScript rendering; save rendered output to a file and use ctx_index\n\n\
RETURNS:\n  Per-source preview windows, source labels, chunk counts, and cache state. Use ctx_search for complete focused passages. Only http/https is allowed; link-local/IMDS/multicast/reserved IP ranges are always blocked; loopback and RFC1918 hosts are allowed unless RPI_CONTEXT_MODE_STRICT_FETCH=1. Responses are capped at 2 MiB and 30 seconds, with at most 5 redirects and 8 URLs per batch. Cache TTL defaults to 24h.\n\n\
EXAMPLE: ctx_fetch_and_index(requests: [{url: \"https://react.dev/\", source: \"react\"}, {url: \"https://vuejs.org/\", source: \"vue\"}], concurrency: 2)"
        }
        "ctx_stats" => {
            "Read-only diagnostics for the current project: indexed source/chunk counts, storage path, tool call counts, bytes sandboxed/indexed/returned and a context-savings summary. Use after running context-mode tools or when the user asks how much context was saved."
        }
        "ctx_doctor" => {
            "Read-only diagnostics for rpi-context-mode: reports runtime availability for supported languages, bundled SQLite FTS5 self-test, storage path, store access, shell execution self-test, fetch SSRF mode, sensitive-path guard and plugin ABI. No CLI execution or network is needed."
        }
        "ctx_upgrade" => {
            "Return the supported rpi extension update commands for rpi-context-mode without running them or touching the network. Use when the user asks how to update the extension; tell them to restart or reload the rpi session afterwards."
        }
        "ctx_purge" => {
            "DESTRUCTIVE: permanently delete indexed content and metrics. Cannot be undone. Requires confirm:true.\n\n\
WHEN:\n  - The user explicitly asks to clear a specific indexed source or reset the whole project knowledge base\n\n\
WHEN NOT:\n  - The user says 'reset', 'clear', or 'wipe' without naming a scope; ask which scope first\n  - The user wants to free memory or improve performance; run ctx_stats first instead\n\n\
SCOPES (pass at most one):\n  - `source`: delete sources whose label contains the given text; metrics and other sources are preserved.\n  - `scope: \"project\"`: wipe the entire project knowledge base, fetch cache and metrics.\n\n\
CONTRACT:\n  - confirm:true is required; confirm:false returns 'purge cancelled'.\n  - `source` combined with `scope: \"project\"` returns an ambiguity error.\n  - Bare {confirm:true} maps to a project wipe for compatibility."
        }
        "ctx_insight" => {
            "Read-only local context-saving insight report: storage size, indexed sources/chunks, bytes kept out of context versus returned, tool usage counts, and the most recent sources. Does not open a browser or contact a hosted dashboard."
        }
        _ => "Unknown context-mode tool.",
    }
}

pub fn parameters(name: &str) -> Value {
    match name {
        "ctx_execute" => json!({
            "type": "object",
            "additionalProperties": true,
            "properties": {
                "language": {
                    "type": "string",
                    "enum": ["javascript", "typescript", "python", "shell", "ruby", "go", "rust", "php", "perl", "r", "elixir", "csharp"],
                    "description": "Runtime language."
                },
                "code": {
                    "type": "string",
                    "description": "Source code to execute. Use console.log (JS/TS), print (Python/Ruby/Perl/R), echo (Shell/PHP), fmt.Println (Go), IO.puts (Elixir), or Console.WriteLine (C#) to emit your summary. Max 512 KiB."
                },
                "timeout": {
                    "type": "integer",
                    "minimum": 100,
                    "maximum": 600000,
                    "default": 30000,
                    "description": "Max execution time in milliseconds (default 30000, max 600000). The process tree is killed on timeout unless `background` is true."
                },
                "background": {
                    "type": "boolean",
                    "default": false,
                    "description": "Detach the process after `timeout` instead of killing it, returning partial output and keeping the process running for shutdown cleanup."
                },
                "cwd": {
                    "type": "string",
                    "description": "Optional working directory for shell commands; must resolve inside the project root. Non-shell languages run from the private sandbox directory."
                },
                "intent": {
                    "type": "string",
                    "description": "What to look for in large output. When provided and output exceeds 5,000 bytes, output is indexed and only matching section titles + previews are returned; use ctx_search to retrieve full passages."
                }
            },
            "required": ["language", "code"]
        }),
        "ctx_execute_file" => json!({
            "type": "object",
            "additionalProperties": true,
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Workspace-relative path or absolute path inside the project root to a regular UTF-8 file (max 512 KiB). Sensitive paths are denied."
                },
                "language": {
                    "type": "string",
                    "enum": ["javascript", "typescript", "python", "shell", "ruby", "go", "rust", "php", "perl", "r", "elixir", "csharp"],
                    "description": "Runtime language."
                },
                "code": {
                    "type": "string",
                    "description": "Code that processes `FILE_CONTENT` (available as a language-level variable, and as an environment variable for files up to 8 KiB). Print a bounded summary."
                },
                "timeout": {
                    "type": "integer",
                    "minimum": 100,
                    "maximum": 600000,
                    "default": 30000,
                    "description": "Max execution time in milliseconds."
                },
                "intent": {
                    "type": "string",
                    "description": "Index large output and return matching section titles + previews instead of full output."
                }
            },
            "required": ["path", "language", "code"]
        }),
        "ctx_batch_execute" => json!({
            "type": "object",
            "additionalProperties": true,
            "properties": {
                "commands": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 16,
                    "description": "Shell commands to execute as a batch (1-16 entries). Output is labeled by the section header and indexed together.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "label": {
                                "type": "string",
                                "description": "Section header for this command's output, e.g. 'README' or 'Source Tree'."
                            },
                            "command": {
                                "type": "string",
                                "description": "Shell command to execute (max 8192 bytes)."
                            }
                        },
                        "required": ["command"]
                    }
                },
                "queries": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 8,
                    "items": {"type": "string"},
                    "description": "Search queries to extract information from indexed output (1-8 non-blank strings)."
                },
                "timeout": {
                    "type": "integer",
                    "minimum": 100,
                    "maximum": 600000,
                    "default": 60000,
                    "description": "Max execution time in ms (default 60000). With concurrency 1 the value is a shared batch budget; with concurrency>1 it applies per command."
                },
                "concurrency": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 8,
                    "default": 1,
                    "description": "Max commands to run in parallel (1-8, default 1). Keep at 1 for CPU-bound or stateful commands."
                },
                "cwd": {
                    "type": "string",
                    "description": "Optional working directory for all shell commands; must resolve inside the project root."
                },
                "query_scope": {
                    "type": "string",
                    "enum": ["batch", "global"],
                    "default": "batch",
                    "description": "Scope for queries: 'batch' searches only chunks produced by this batch; 'global' searches the entire persistent index."
                }
            },
            "required": ["commands", "queries"]
        }),
        "ctx_index" => json!({
            "type": "object",
            "additionalProperties": true,
            "properties": {
                "content": {
                    "type": "string",
                    "description": "Raw text/markdown to index. Provide this OR `path` (at least one is required)."
                },
                "path": {
                    "type": "string",
                    "description": "File OR directory path to read and index; relative paths resolve from the project root. Provide this OR `content`."
                },
                "source": {
                    "type": "string",
                    "description": "Label for the indexed content (max 300 bytes), e.g. 'project-docs'. Use it later with ctx_search(source: ...)."
                },
                "include": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Directory-only: glob patterns to include (default: all matching extensions). Supports * and ** against relative paths."
                },
                "exclude": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Directory-only: glob patterns to exclude. Merged with default ignored directories."
                },
                "maxDepth": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 20,
                    "default": 5,
                    "description": "Directory-only: max recursion depth from root (default 5)."
                },
                "maxFiles": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 1000,
                    "default": 200,
                    "description": "Directory-only: hard cap on files indexed (default 200)."
                },
                "extensions": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Directory-only: allowed file extensions (default: .md .mdx .txt .json .yaml .yml .ts .tsx .js .jsx .py .rs .go .sh)."
                },
                "respectGitignore": {
                    "type": "boolean",
                    "default": true,
                    "description": "Directory-only: apply nearest root .gitignore patterns (default true; negation lines are ignored)."
                },
                "followSymlinks": {
                    "type": "boolean",
                    "default": false,
                    "description": "Directory-only: follow symlinks that stay inside the indexed root (default false)."
                }
            }
        }),
        "ctx_search" => json!({
            "type": "object",
            "additionalProperties": true,
            "properties": {
                "queries": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 8,
                    "items": {"type": "string"},
                    "description": "Array of search queries (at least one, non-blank). Batch related questions in one call."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 2,
                    "default": 2,
                    "description": "Results per query (default: 2, maximum: 2)."
                },
                "source": {
                    "type": "string",
                    "description": "Filter to a specific indexed source (partial label match)."
                },
                "contentType": {
                    "type": "string",
                    "enum": ["code", "prose"],
                    "description": "Filter results by content type: 'code' or 'prose'."
                },
                "sort": {
                    "type": "string",
                    "enum": ["relevance", "timeline"],
                    "default": "relevance",
                    "description": "Sort mode: 'relevance' (default, BM25 ranked) or 'timeline' (newest first)."
                }
            },
            "required": ["queries"]
        }),
        "ctx_fetch_and_index" => json!({
            "type": "object",
            "additionalProperties": true,
            "properties": {
                "url": {
                    "type": "string",
                    "description": "Single http(s) URL to fetch and index (`requests` wins when both are provided)."
                },
                "source": {
                    "type": "string",
                    "description": "Label for the indexed content when using single `url`."
                },
                "requests": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 8,
                    "description": "Batch shape: array of {url, source?} entries (1-8). Use with concurrency>1 for parallel fetch.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "url": {"type": "string", "description": "http(s) URL to fetch."},
                            "source": {"type": "string", "description": "Optional label for this URL."}
                        },
                        "required": ["url"]
                    }
                },
                "concurrency": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 8,
                    "default": 1,
                    "description": "Max URLs to fetch in parallel (1-8, default 1). Indexing is always serial."
                },
                "force": {
                    "type": "boolean",
                    "description": "Skip cache and re-fetch even if the URL was recently indexed."
                },
                "ttl": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Override cache freshness window in milliseconds (0 bypasses cache like force:true; default 24h)."
                }
            }
        }),
        "ctx_stats" => json!({
            "type": "object",
            "additionalProperties": true,
            "properties": {}
        }),
        "ctx_doctor" => json!({
            "type": "object",
            "additionalProperties": true,
            "properties": {}
        }),
        "ctx_upgrade" => json!({
            "type": "object",
            "additionalProperties": true,
            "properties": {}
        }),
        "ctx_purge" => json!({
            "type": "object",
            "additionalProperties": true,
            "properties": {
                "confirm": {
                    "type": "boolean",
                    "description": "MUST be true. Destructive operation; false returns 'purge cancelled'."
                },
                "source": {
                    "type": "string",
                    "description": "Delete sources whose label contains this text; other sources and metrics are preserved. Cannot be combined with scope:'project'."
                },
                "scope": {
                    "type": "string",
                    "enum": ["project"],
                    "description": "'project' wipes the entire project knowledge base, fetch cache and metrics."
                }
            },
            "required": ["confirm"]
        }),
        "ctx_insight" => json!({
            "type": "object",
            "additionalProperties": true,
            "properties": {}
        }),
        _ => json!({"type": "object", "additionalProperties": true, "properties": {}}),
    }
}

pub fn prompt_metadata(name: &str) -> Value {
    let (snippet, guidelines): (&str, Vec<&str>) = match name {
        "ctx_execute" => (
            "Run code or shell commands in a temp sandbox; only printed output enters context.",
            vec![
                "Use ctx_execute when command output may be large or needs filtering/aggregation; prefer an existing CLI (git, rg, jq, gh) when it is the clearest reliable tool.",
                "Do not print huge raw outputs: print a bounded summary, or pass `intent` so large output is indexed and only matches are returned.",
                "The sandbox is a temp directory under the user account, not a kernel sandbox; use native tools for small guaranteed-safe work.",
            ],
        ),
        "ctx_execute_file" => (
            "Process one workspace file through FILE_CONTENT without loading it into context.",
            vec![
                "Use ctx_execute_file for large/structured files when you need derived facts, not exact contents.",
                "Print a bounded summary; pass `intent` for large output so matches are returned via the index.",
                "Use the native read tool when you need exact file contents for editing.",
            ],
        ),
        "ctx_batch_execute" => (
            "Run several shell commands, index all outputs, and answer related queries in one call.",
            vec![
                "Prefer ctx_batch_execute over several ctx_execute calls when gathering multiple related outputs in one research step.",
                "Use concurrency > 1 only for independent I/O-bound commands; keep concurrency 1 for CPU-bound or stateful commands.",
            ],
        ),
        "ctx_index" => (
            "Index local inline content, files, or a bounded directory into the searchable FTS5 store.",
            vec![
                "Use ctx_index for documentation or references you will search later; pass a stable `source` label.",
                "Use ctx_fetch_and_index for URLs and ctx_batch_execute for ephemeral command output.",
            ],
        ),
        "ctx_search" => (
            "Search previously indexed content with batched queries.",
            vec![
                "Use ctx_search only after content was indexed by ctx_index, ctx_fetch_and_index, ctx_batch_execute, or large ctx_execute output.",
                "Batch related questions in one `queries` array and narrow with `source` or `contentType` when known.",
                "If the knowledge base is empty, gather or index the source first instead of repeating searches.",
            ],
        ),
        "ctx_fetch_and_index" => (
            "Fetch HTTP(S) pages or documents into the index without returning raw pages.",
            vec![
                "Use ctx_fetch_and_index for docs/changelogs/API references, then ctx_search to retrieve passages.",
                "Use ctx_index for local content; pages that require JavaScript rendering must be saved to a file first.",
            ],
        ),
        "ctx_stats" => (
            "Show context savings, index counts, and tool usage statistics for this project.",
            vec!["Use ctx_stats when asked how much context was saved or what has been indexed."],
        ),
        "ctx_doctor" => (
            "Diagnose runtimes, SQLite FTS5, storage, and execution health.",
            vec!["Run ctx_doctor when context-mode tools fail or before reporting an environment issue."],
        ),
        "ctx_upgrade" => (
            "Show the supported commands for updating the rpi-context-mode extension.",
            vec!["Use ctx_upgrade when asked how to update the extension; it returns commands and does not run them."],
        ),
        "ctx_purge" => (
            "Permanently delete indexed sources or reset the project knowledge base (requires confirm:true).",
            vec![
                "Only call ctx_purge after the user explicitly confirms which scope to delete.",
                "Run ctx_stats first when the user is unsure what will be removed.",
            ],
        ),
        "ctx_insight" => (
            "Show a local context-saving insight report with source and tool usage breakdown.",
            vec!["Use ctx_insight for a compact local overview; it opens no browser and contacts no network."],
        ),
        _ => ("", vec![]),
    };
    json!({
        "promptSnippet": snippet,
        "promptGuidelines": guidelines,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_has_description_schema_and_prompt_metadata() {
        for name in ALL_TOOLS {
            assert!(!description(name).trim().is_empty(), "{name}");
            let schema = parameters(name);
            assert_eq!(schema["type"], "object", "{name}");
            assert!(schema["properties"].is_object(), "{name}");
            let meta = prompt_metadata(name);
            assert!(
                !meta["promptSnippet"].as_str().unwrap().is_empty(),
                "{name}"
            );
            assert!(
                !meta["promptGuidelines"].as_array().unwrap().is_empty(),
                "{name}"
            );
        }
    }

    #[test]
    fn schema_advertises_expected_required_fields() {
        assert_eq!(
            parameters("ctx_execute")["required"],
            json!(["language", "code"])
        );
        assert_eq!(parameters("ctx_search")["required"], json!(["queries"]));
        assert_eq!(
            parameters("ctx_batch_execute")["required"],
            json!(["commands", "queries"])
        );
        assert_eq!(parameters("ctx_purge")["required"], json!(["confirm"]));
    }

    #[test]
    fn no_reserved_host_context_is_advertised() {
        for name in ALL_TOOLS {
            let text = parameters(name).to_string();
            assert!(!text.contains("__rpi"), "{name}");
        }
    }
}
