# rpi-context-mode

[简体中文](README.zh-CN.md)

Context-saving tools for `rpi`, modeled after
[`pi-context-mode`](https://github.com/mczhoucn/pi-context-mode): run code in a
temporary sandbox, index large outputs or documentation into a bundled SQLite
FTS5 knowledge base, and retrieve only focused passages later.

The extension is a native Rust `cdylib` pinned to `rpi-plugin-sdk =0.31.0`,
with `#![forbid(unsafe_code)]`. It registers eleven `ctx_*` tools plus the
`/context-mode` command.

## Install

From a checkout:

```sh
rpi install --path .
```

From a published GitHub release (once a `rpi-context-mode-v<version>` release exists):

```sh
rpi install rpi-context-mode --github sternelee/rpi-context-mode
```

Restart or reload the rpi session after installing. Building requires Rust 1.88
or newer; the bundled SQLite C source is compiled by `rusqlite`'s `bundled`
feature (a C compiler is needed on the build host).

## Tools

| Tool | Purpose |
| --- | --- |
| `ctx_execute` | Run code or a shell command in a private temp directory; only printed output enters context. |
| `ctx_execute_file` | Process one workspace file through `FILE_CONTENT` without loading the file into context. |
| `ctx_batch_execute` | Run 1–16 shell commands (optional concurrency), index all outputs, and answer 1–8 queries in one call. |
| `ctx_index` | Index inline content, one file, or a bounded directory into the FTS5 store. |
| `ctx_search` | Search indexed content with batched queries, source/content-type filters and relevance or timeline sort. |
| `ctx_fetch_and_index` | Fetch 1–8 HTTP(S) URLs into the index without returning raw pages. |
| `ctx_stats` | Show index counts, storage path, tool calls, bytes and a context-savings summary. |
| `ctx_doctor` | Diagnose runtime availability, FTS5, storage, shell execution and security modes. |
| `ctx_upgrade` | Return the supported rpi update commands without running them. |
| `ctx_purge` | Permanently delete one source or reset the project knowledge base (`confirm: true` required). |
| `ctx_insight` | Show a local context-saving report; opens no browser and contacts no network. |

Every tool carries model-facing `promptSnippet` / `promptGuidelines` metadata via
`register_tool_prompt` when the host supports it.

### Context-saving thresholds

- `ctx_execute` / `ctx_execute_file`:
  - output over **5,000 bytes** with `intent` → output is indexed and only
    matching section titles + previews are returned (plus searchable terms);
  - output over **100 KiB** without `intent` → output is indexed and a pointer
    with source label is returned instead of raw content;
  - smaller output is returned directly after a fenced echo of the executed
    source (or `path=...` for `ctx_execute_file`).
- `ctx_execute` echo includes the executed source, capped at 2,000 characters
  for the echo only; the full code always reaches the sandbox.
- `ctx_batch_execute` always indexes combined output under
  `batch:<labels>` and returns section inventory + query matches; queries
  default to `query_scope: "batch"`.
- `ctx_search` returns at most 2 excerpts per query (default `limit: 2`,
  maximum 2) and caps total output at 40 KiB.
- `ctx_index` directory walks default to extensions
  `.md .mdx .txt .json .yaml .yml .ts .tsx .js .jsx .py .rs .go .sh`,
  depth 5, 200 files, 2 MiB per file and 16 MiB total.

## Execution sandbox

`ctx_execute`, `ctx_execute_file` and `ctx_batch_execute` run as the current
user. The "sandbox" is a private temporary directory under
`~/.rpi/context-mode/tmp/`, plus:

- a scrubbed environment (removes `BASH_ENV`, `ENV`, `NODE_OPTIONS`,
  `PYTHONSTARTUP`, `RUBYOPT`, `PERL5OPT`, `RUSTFLAGS`, `PHPRC`, .NET/CLR
  injection variables and similar hooks);
- a per-call timeout (default 30,000 ms; max 600,000 ms; batch default 60,000 ms)
  that kills the spawned process group;
- cooperative cancellation from the rpi tool lifecycle;
- a combined 4 MiB stdout/stderr cap (the process is killed when exceeded);
- a deny-only guardrail for obvious disk-wipe commands (`rm -rf /`, `mkfs`,
  `dd if=/dev/zero of=/dev`, `shutdown`, …).

It is **not** a kernel or container sandbox and has the user's filesystem and
network permissions. `background: true` detaches the process after the timeout,
returns partial output, and tracks the PID so plugin shutdown kills it and
removes its temp directory.

Supported languages and detected runtimes: `shell`, `python`, `javascript`,
`typescript`, `ruby`, `go`, `rust` (rustc compile + run), `php`, `perl`, `r`,
`elixir`, `csharp` (`dotnet-script` or `dotnet script`). Missing runtimes
produce a clear error; run `ctx_doctor` to list what is available.

`ctx_execute_file` binds the file contents before your code for
JavaScript/TypeScript (`const FILE_CONTENT`), Python/Ruby/R (`FILE_CONTENT`),
PHP/Perl (`$FILE_CONTENT`), shell (`$FILE_CONTENT`) and Elixir
(`file_content`). Files are limited to 512 KiB. `FILE_CONTENT` is also passed as
an environment variable for files up to 8 KiB (environment blocks are size-limited); Go and Rust scripts can
read the environment variable for those smaller files. Files containing a NUL
byte are rejected. The path must stay inside the project root and is checked
against sensitive-file patterns.

## Indexing and search

Storage is per project, keyed by a SHA-256 hash of the canonical project root:

```text
~/.rpi/context-mode/projects/<16-hex>.db
```

Environment overrides:

| Variable | Effect |
| --- | --- |
| `RPI_CONTEXT_MODE_DIR` | Override the state directory (`~/.rpi/context-mode`). |
| `RPI_CONTEXT_MODE_DB` | Use an explicit SQLite database path for all projects. |
| `RPI_CONTEXT_MODE_ALLOW_SENSITIVE` | Set to `1`/`true`/`yes` to bypass built-in sensitive-path denial. |
| `RPI_CONTEXT_MODE_STRICT_FETCH` | Set to `1` to also block loopback and RFC1918 fetch targets. |

Schema uses SQLite WAL with `busy_timeout = 5000` and a bundled FTS5 table
(`tokenize='porter unicode61'`) synchronized by triggers, plus a fetch-cache
table and a metrics table.

Chunking is heading-aware markdown sectioning (code fences respected), falling
back to blank-line sections for naturally sectioned output, then splitting
oversized sections at line/whitespace boundaries to roughly 4 KiB. Code chunks
(fenced blocks or code-like signals) are tagged `code`, other chunks `prose`.

`ctx_search` uses FTS5 `bm25(title, content)` with an AND query, then retries
with OR when fewer than `limit` hits are found, then a substring fallback for
partial identifiers. Results include title, source label, content type and a
focused snippet around matched terms. `sort: "timeline"` orders by index time
descending. An empty knowledge base returns guidance toward `ctx_batch_execute`,
`ctx_fetch_and_index` or `ctx_index`.

Directory indexing skips `node_modules`, `.git`, `dist`, `build`, `.next`,
`coverage`, `.venv`, `__pycache__`, `target`, `.DS_Store`, plus root
`.gitignore` patterns (negations ignored) and explicit `exclude` globs.
`include`, `exclude` and `.gitignore` use simple `*`/`**`/`?` glob matching.
Symlinks are skipped unless `followSymlinks: true`; followed symlinks must stay
inside the indexed root and loops are tracked.

Sensitive paths are denied for `ctx_execute_file`, `ctx_index` and directory
walks: `.env`, `.env.*`, `*.pem`, `*.key`, `id_rsa`/`id_dsa`/`id_ecdsa`/
`id_ed25519`, credential files (`credentials`, `credentials.json`,
`secrets.json`, `.git-credentials`, `.netrc`, `.npmrc`, `.pypirc`) and paths
inside `.ssh`, `.aws`, `.gnupg`, `.kube`, `.docker`.

## Fetching URLs

`ctx_fetch_and_index` accepts a single `url` or `requests: [{url, source?}]`
(up to 8 entries) with optional `concurrency` (1–8), `force` and `ttl` in
milliseconds (default 24h).

- Only `http:` and `https:` schemes are allowed.
- Always blocked: link-local/IMDS (`169.254.0.0/16`, `fe80::/10`),
  `0.0.0.0/8`, multicast/reserved (`224.0.0.0+`, `ff00::/8`) and unspecified
  IPv6. Hostnames are resolved before fetching so DNS answers are checked.
- Loopback and RFC1918 targets are allowed by default for local development;
  set `RPI_CONTEXT_MODE_STRICT_FETCH=1` to block them.
- Redirects are followed manually up to 5 hops, revalidating every target.
- Response bodies are capped at 2 MiB, timeout is 30 seconds, and
  `Content-Length` is checked before reading.
- `application/json` / `+json` is pretty-printed; HTML/XHTML/XML is converted
  to text with scripts/styles/nav/footer removed; other content is stored as
  text. JavaScript-rendered pages must be saved to a file first.
- Cache key includes both `source` and `url`; cached responses return only
  metadata and a pointer to `ctx_search`, never the page body.

## Security and limitations

- This is a context-saving tool, not a security boundary. Treat page/file
  content as untrusted data and avoid running commands you would not run in a
  normal shell. `ctx_execute`/`ctx_batch_execute` intentionally allow arbitrary
  commands and network access, with only a deny-only guardrail.
- `ctx_search`/`ctx_index`/`ctx_execute_file` confine paths to the project root
  where documented; `ctx_index` accepts absolute paths for explicit files but
  still applies the sensitive-path policy.
- Compared with `pi-context-mode`, this extension does **not** provide:
  cross-host session capture/compaction recovery, per-session timeline events
  from host transcripts, multi-adapter hook installation, the Node CLI/subagent
  integration, a hosted Insight dashboard, or automatic npm-based upgrade.
  `ctx_insight` is a local report and `ctx_upgrade` only prints update commands.
- `ctx_purge` wipes the project's knowledge base/fetch cache/metrics or removes
  sources matching `source`; it does not delete session transcripts.

## `/context-mode` command

```text
/context-mode [status|stats|insight|doctor|purge confirm]
```

- `status` (default): version, store path and index counts for the process
  working directory.
- `stats` / `insight` / `doctor`: same reports as the corresponding tools.
- `purge confirm`: required confirmation form; wipes the project knowledge base
  and metrics. Bare `purge` refuses and prints instructions.

## Development

```sh
cargo fmt --all -- --check
cargo test --offline --locked
cargo clippy --offline --locked --all-targets --no-deps -- -D warnings
cargo build --offline --locked --release
```

Tests cover chunking, FTS5 index/search/purge, fallback search, schema/prompt
metadata, path containment and sensitive files, directory walks, shell
execution, timeout, cancellation, output cap, execute_file injection, batch
search, purge confirmation, stats/insight/doctor output, polling/cancel/
lifecycle handling. Release packaging lives in `scripts/release-asset.py`; the
workflow builds six platform archives plus an optional
`rpi-context-mode-skill.tar.gz`.
