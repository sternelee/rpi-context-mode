# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Native Rust `rpi-context-mode` extension modeled after `pi-context-mode`.
- Eleven tools: `ctx_execute`, `ctx_execute_file`, `ctx_batch_execute`,
  `ctx_index`, `ctx_search`, `ctx_fetch_and_index`, `ctx_stats`, `ctx_doctor`,
  `ctx_upgrade`, `ctx_purge`, `ctx_insight`.
- Bundled SQLite FTS5 knowledge base with heading-aware chunking, BM25 search,
  OR and substring fallbacks, source/content-type/time filters and 24h fetch cache.
- Bounded polyglot sandbox execution with runtime detection, scrubbed env,
  timeout, cancellation, background process tracking and 4 MiB output cap.
- Intent-driven indexing for output over 5 KiB and automatic indexing over 100 KiB.
- HTTP(S) fetch with SSRF guard, manual redirect validation and HTML→text conversion.
- Project-scoped storage under `~/.rpi/context-mode/projects/<hash>.db` with
  `RPI_CONTEXT_MODE_DIR` / `RPI_CONTEXT_MODE_DB` overrides.
- `/context-mode [status|stats|insight|doctor|purge confirm]` command.
- Native prompt metadata (`register_tool_prompt`) and worker/cancellation/lifecycle
  integration for async tool calls.
- Optional `context-mode` skill, bilingual README, CI and prebuilt release workflows.
