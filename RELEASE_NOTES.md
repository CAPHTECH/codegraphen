# Release Notes

## v0.1.1

Global-mode safety fixes for machine-wide MCP and agent hook installations:

- **Lazy global MCP startup**: when launched without `--repo` / `--db` outside
  any git repository, `codegraphen mcp` no longer creates a stray
  `.codegraphen/index.db` in the current working directory. Omitting `repo` in a
  tool call returns a clear error instead, while passing `repo` works normally.
  When launched inside a git repository/worktree, that workspace is
  auto-detected as the default.
- **Git-only hook guard**: `codegraphen hook` now skips syncing (still printing
  `{}`) when the target file is outside any git repository, preventing stray
  `.codegraphen/` directories under `~` or config folders.

## v0.1.0

Initial open-source release of CodeGraphen — an incremental multi-language code
graph indexer, CLI, and stdio MCP server built on
[HigherGraphen](https://github.com/CAPHTECH/higher-graphen).

Highlights:

- **Multi-language AST analysis**: supports Rust (`.rs`), TypeScript (`.ts`,
  `.mts`, `.cts`), TSX (`.tsx`), JavaScript / JSX (`.js`, `.jsx`, `.mjs`,
  `.cjs`), Python (`.py`), Go (`.go`), Kotlin (`.kt`, `.kts`), Swift (`.swift`),
  and PHP (`.php`) via tree-sitter with language-family call-resolution
  isolation.
- **Incremental atomic sync**: SHA-256 change detection, parallel parsing,
  single atomic HigherGraphen `SpacePatch` updates, cross-file unresolved stub
  rebinding and GC, and row-level SQLite WAL diff commits.
- **Strict and `--lenient` parse modes**: fails without advancing watermarks
  on syntax errors by default; `--lenient` skips broken files while preserving
  their previous indexed state and reporting warnings.
- **Token-efficient CLI and stdio MCP server**: ranked `search`, `outline`,
  `context` (with `--signatures`), `brief`, file-grouped `callers` / `callees`,
  bidirectional SQLite BFS `path`, HigherGraphen `cycles`, and `stats`. Warm
  JSON-RPC 2.0 MCP server with `--auto-sync`.
- **Git worktree & agent hook support**: per-worktree isolated
  `.codegraphen/index.db`, WAL-safe `VACUUM INTO` auto-seeding from the main
  worktree, optional `repo` dynamic routing on all MCP tools, CLI root
  auto-discovery, and `codegraphen hook --lenient`.
- **Formal verification**: core sync protocol and symbol resolution precedence
  models verified with `xiryu` (`specs/xiryu/`).
