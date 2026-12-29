//! Persistent BoDD Phase A boundary specification for the Elixir analyzer.
//!
//! This module contains only pure domain constants, helper functions, and the
//! [`ElixirExtractor`] contract trait. It performs no filesystem, SQLite, git,
//! network, or `tree-sitter` operations.

use crate::error::Result;
use crate::model::ExtractedFile;

/// Canonical analyzer language identifier for Elixir source files.
pub const ELIXIR_LANGUAGE_ID: &str = "elixir";

/// File extensions handled by the Elixir analyzer (without leading dots).
pub const ELIXIR_EXTENSIONS: &[&str] = &["ex", "exs"];

/// Prefix used to encode declared Elixir default-argument minimum arities inside
/// [`crate::model::ExtractedFile::import_aliases`] (and persisted in `mod_path_aliases`).
pub const ELIXIR_MIN_ARITY_PREFIX: &str = "__elixir_min_arity__:";

/// Prefix used to mark Elixir macro/guard definitions (`defmacro`, `defmacrop`, `defguard`,
/// `defguardp`) inside [`crate::model::ExtractedFile::import_aliases`] (and persisted in
/// `mod_path_aliases`).
pub const ELIXIR_MACRO_PREFIX: &str = "__elixir_macro__:";

/// Prefix used to mark Elixir private definitions (`defp`, `defmacrop`, `defguardp`)
/// inside [`crate::model::ExtractedFile::import_aliases`] (and persisted in
/// `mod_path_aliases`).
pub const ELIXIR_PRIVATE_PREFIX: &str = "__elixir_private__:";

/// Hint attached to [`crate::model::SymbolRefTarget::owner_type`] for same-module local calls
/// (allowing binding to private `defp` / `defmacrop` / `defguardp` definitions in the same file).
pub const ELIXIR_LOCAL_CALL_HINT: &str = "__elixir_local__";

/// Prefix used to persist compact per-file stubless-reference hints (captures, struct literals,
/// protocol implementations, and `@behaviour` references) inside
/// [`crate::model::ExtractedFile::import_aliases`] (and `mod_path_aliases`).
pub const ELIXIR_REF_HINT_PREFIX: &str = "__elixir_ref_hint__:";

/// Callable-kind hint attached to [`crate::model::SymbolRefTarget::owner_type`] when a call
/// resolves through `import Mod, only: :functions`.
pub const ELIXIR_ONLY_FUNCTIONS_HINT: &str = "__elixir_only__:functions";

/// Callable-kind hint attached to [`crate::model::SymbolRefTarget::owner_type`] when a call
/// resolves through `import Mod, only: :macros`.
pub const ELIXIR_ONLY_MACROS_HINT: &str = "__elixir_only__:macros";

/// Reserved Elixir module attributes that are NOT emitted as [`crate::model::SymbolKind::Const`].
pub const RESERVED_ELIXIR_ATTRIBUTES: &[&str] = &[
    "doc",
    "moduledoc",
    "typedoc",
    "spec",
    "type",
    "typep",
    "opaque",
    "callback",
    "macrocallback",
    "optional_callbacks",
    "behaviour",
    "impl",
    "derive",
    "enforce_keys",
    "compile",
    "deprecated",
    "since",
    "vsn",
    "external_resource",
    "before_compile",
    "after_compile",
    "on_definition",
    "on_load",
    "dialyzer",
    "tag",
    "moduletag",
    "describetag",
    "fallback_to_any",
    "struct",
];

/// Formats an Elixir function or macro symbol name with its canonical arity (`name/arity`).
#[must_use]
pub fn format_elixir_arity_name(name: &str, arity: usize) -> String {
    format!("{name}/{arity}")
}

/// Splits a canonical Elixir `name/arity` string into `(base_name, arity)`.
///
/// Returns `Some` only when there is a `'/'`, the prefix before the last `'/'` is
/// non-empty, and the suffix after the last `'/'` consists solely of ASCII digits
/// that parse as a `usize`.
#[must_use]
pub fn split_elixir_arity_name(name: &str) -> Option<(&str, usize)> {
    let (prefix, suffix) = name.rsplit_once('/')?;
    if prefix.is_empty() || suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let arity = suffix.parse::<usize>().ok()?;
    Some((prefix, arity))
}

/// Normalizes an Elixir module alias expression into canonical `"::"`-joined form.
///
/// Collapses inline whitespace, strips an optional leading `Elixir.` prefix, strips
/// surrounding dots, splits on `.` while trimming each segment and dropping empty
/// segments, and joins the remaining segments with `"::"`.
#[must_use]
pub fn normalize_elixir_module_name(raw: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let without_prefix = collapsed
        .strip_prefix("Elixir.")
        .unwrap_or(collapsed.as_str());
    let trimmed = without_prefix.trim_matches('.');
    trimmed
        .split('.')
        .map(str::trim)
        .filter(|seg| !seg.is_empty())
        .collect::<Vec<_>>()
        .join("::")
}

/// Returns `true` when `rel_path` denotes an Elixir test file (`test/...`, `.../test/...`,
/// or a basename ending with `_test.exs`). Backslashes are normalized to `/`.
#[must_use]
pub fn is_elixir_test_path(rel_path: &str) -> bool {
    let norm = rel_path.replace('\\', "/");
    if norm.starts_with("test/") || norm.contains("/test/") {
        return true;
    }
    let basename = norm.rsplit('/').next().unwrap_or(norm.as_str());
    basename.ends_with("_test.exs")
}

/// Formats an ExUnit test symbol name from an optional enclosing `describe` label and description.
///
/// Collapses internal whitespace and trims both parts. Returns `format!("test:{desc}")` when
/// `describe` is `None` or empty, or `format!("test:{grp}: {desc}")` otherwise.
#[must_use]
pub fn format_exunit_test_name(describe: Option<&str>, description: &str) -> String {
    let desc = collapse_inline(description);
    match describe.map(collapse_inline) {
        Some(grp) if !grp.is_empty() => format!("test:{grp}: {desc}"),
        _ => format!("test:{desc}"),
    }
}

/// Encodes a symbol's declared minimum accepted arity (for functions with default arguments)
/// as a `(key, value)` pair suitable for storage in `ExtractedFile::import_aliases`.
#[must_use]
pub fn encode_elixir_min_arity_entry(sym_id: &str, min_arity: usize) -> (String, String) {
    (
        format!("{ELIXIR_MIN_ARITY_PREFIX}{sym_id}"),
        format!("{ELIXIR_MIN_ARITY_PREFIX}{min_arity}"),
    )
}

/// Decodes a `(key, value)` pair previously produced by [`encode_elixir_min_arity_entry`].
///
/// Returns `Some((sym_id, min_arity))` only when both `key` and `value` start with
/// [`ELIXIR_MIN_ARITY_PREFIX`], `sym_id` is non-empty, and `min_arity` parses as a `usize`.
#[must_use]
pub fn decode_elixir_min_arity_entry<'a>(key: &'a str, val: &str) -> Option<(&'a str, usize)> {
    let sym_id = key.strip_prefix(ELIXIR_MIN_ARITY_PREFIX)?;
    let arity_str = val.strip_prefix(ELIXIR_MIN_ARITY_PREFIX)?;
    if sym_id.is_empty() || arity_str.is_empty() || !arity_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let min_arity = arity_str.parse::<usize>().ok()?;
    Some((sym_id, min_arity))
}

/// Encodes a symbol ID as an Elixir macro/guard definition (`defmacro`, `defmacrop`,
/// `defguard`, `defguardp`) for storage in `ExtractedFile::import_aliases`.
#[must_use]
pub fn encode_elixir_macro_entry(sym_id: &str) -> (String, String) {
    (
        format!("{ELIXIR_MACRO_PREFIX}{sym_id}"),
        ELIXIR_MACRO_PREFIX.to_owned(),
    )
}

/// Decodes a `(key, value)` pair previously produced by [`encode_elixir_macro_entry`].
///
/// Returns `Some(sym_id)` only when `value == ELIXIR_MACRO_PREFIX`, `key` starts with
/// [`ELIXIR_MACRO_PREFIX`], and the stripped `sym_id` is non-empty.
#[must_use]
pub fn decode_elixir_macro_entry<'a>(key: &'a str, val: &str) -> Option<&'a str> {
    if val != ELIXIR_MACRO_PREFIX {
        return None;
    }
    let sym_id = key.strip_prefix(ELIXIR_MACRO_PREFIX)?;
    (!sym_id.is_empty()).then_some(sym_id)
}

/// Encodes a symbol ID as an Elixir private definition (`defp`, `defmacrop`, `defguardp`)
/// for storage in `ExtractedFile::import_aliases`.
#[must_use]
pub fn encode_elixir_private_entry(sym_id: &str) -> (String, String) {
    (
        format!("{ELIXIR_PRIVATE_PREFIX}{sym_id}"),
        ELIXIR_PRIVATE_PREFIX.to_owned(),
    )
}

/// Decodes a `(key, value)` pair previously produced by [`encode_elixir_private_entry`].
///
/// Returns `Some(sym_id)` only when `value == ELIXIR_PRIVATE_PREFIX`, `key` starts with
/// [`ELIXIR_PRIVATE_PREFIX`], and the stripped `sym_id` is non-empty.
#[must_use]
pub fn decode_elixir_private_entry<'a>(key: &'a str, val: &str) -> Option<&'a str> {
    if val != ELIXIR_PRIVATE_PREFIX {
        return None;
    }
    let sym_id = key.strip_prefix(ELIXIR_PRIVATE_PREFIX)?;
    (!sym_id.is_empty()).then_some(sym_id)
}

/// Encodes a compact per-file stubless-reference hint (e.g. `"fn:foo"` or `"ty:User"`)
/// for storage in `ExtractedFile::import_aliases`.
#[must_use]
pub fn encode_elixir_ref_hint_entry(hint: &str) -> (String, String) {
    (
        format!("{ELIXIR_REF_HINT_PREFIX}{hint}"),
        ELIXIR_REF_HINT_PREFIX.to_owned(),
    )
}

/// Decodes a `(key, value)` pair previously produced by [`encode_elixir_ref_hint_entry`].
///
/// Returns `Some(hint)` only when `value == ELIXIR_REF_HINT_PREFIX`, `key` starts with
/// [`ELIXIR_REF_HINT_PREFIX`], and the stripped `hint` is non-empty.
#[must_use]
pub fn decode_elixir_ref_hint_entry<'a>(key: &'a str, val: &str) -> Option<&'a str> {
    if val != ELIXIR_REF_HINT_PREFIX {
        return None;
    }
    let hint = key.strip_prefix(ELIXIR_REF_HINT_PREFIX)?;
    (!hint.is_empty()).then_some(hint)
}

fn collapse_inline(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Contract for extracting symbols and relations from an Elixir (`.ex` / `.exs`) source file.
///
/// # Preconditions & Postconditions
///
/// 1. **Fail-closed syntax errors**: Any syntax error or missing node in the parsed CST
///    returns `Err(CodeGraphenError::Parse { path, reason })`. Empty or comment-only files
///    succeed and contain only the root `SymbolKind::File` symbol.
/// 2. **Modules, Structs, Protocols, Impls**:
///    - `defmodule Foo.Bar` emits `SymbolKind::Module` with `name = "Bar"` and
///      `qualified_name = "Foo::Bar"`. Nested `defmodule Inner` inside `Foo.Bar` emits
///      `name = "Inner"` and `qualified_name = "Foo::Bar::Inner"`, contained by `Foo::Bar`.
///    - A `defmodule` whose body contains `defstruct` or `defexception` uses
///      `SymbolKind::Struct` (same `name` and `qualified_name`, owning its functions).
///    - `defprotocol Foo.Proto` emits `SymbolKind::Interface`; its `def` heads emit
///      `SymbolKind::Method` (`name/arity`).
///    - `defimpl Foo.Proto, for: Bar.Baz` emits `implements` -> `Foo::Proto` and
///      `references` -> `Bar::Baz`. Each `def`/`defp` inside emits `SymbolKind::Method`
///      with `qualified_name = "Bar::Baz[Foo.Proto]::<fn>/<arity>"` (using dots inside
///      `[...]` to avoid `::` inside brackets for `SymbolIndex`) and `implements_method`
///      -> `Foo::Proto::<fn>/<arity>`. When `for: [T1, T2]`, emit `references` for every
///      target type and use comma-joined scope `T1,T2[Foo.Proto]`.
/// 3. **Functions, Macros, Guards, Delegates**:
///    - `def`, `defp`, `defmacro`, `defmacrop`, `defguard`, `defguardp`, `defdelegate` emit
///      `SymbolKind::Function` (inside `defmodule`/`Struct`/top-level) or `SymbolKind::Method`
///      (inside `defprotocol`/`defimpl`).
///    - Canonical `name` is `<ident>/<max_arity>` (e.g., `sum/1`, `valid?/1`, `fetch!/2`,
///      `empty?/0`).
///    - `when` guards do not increase arity. Zero-arg `def foo do ... end` and
///      `def foo() do ... end` both have arity `0`.
///    - **Multi-clause merging**: All clauses (including bodyless header clauses such as
///      `def fetch(url, opts \\ [])`) sharing `(enclosing_scope, ident, max_arity)` merge
///      into ONE `ExtractedSymbol`: `start_line` is the first clause start line, `end_line`
///      is the last clause end line, `signature` is the first clause trimmed line, and
///      `snippet` is the truncated slice from first clause start byte to last clause end
///      byte (at most 4000 chars). Every clause's calls/references are emitted from this
///      single symbol ID.
///    - Distinct arities (`sum/1` vs `sum/2`) produce distinct symbols.
///    - **Default arguments**: `def fetch(url, opts \\ [])` has canonical symbol `fetch/2`;
///      local calls `fetch(url)` inside the same module bind directly to `<Mod>::fetch/2`.
///      Whenever a merged definition has declared default arguments (`min_arity < max_arity`),
///      it records `encode_elixir_min_arity_entry(&sym_id, min_arity)` in
///      `ExtractedFile::import_aliases`; definitions with `min_arity == max_arity` MUST NOT
///      emit this entry.
///    - `defdelegate foo(a, b), to: Target` defines `<Mod>::foo/2` and emits `calls` ->
///      `<ResolvedTarget>::foo/2`. With `as: :bar`, it emits `calls` -> `<ResolvedTarget>::bar/2`.
/// 4. **Module attributes & Behaviours**:
///    - `@behaviour Mod` emits `implements` from the enclosing module to `<ResolvedMod>`.
///    - `@callback name(args) :: ret` / `@macrocallback name(args) :: ret` emit
///      `SymbolKind::Method` (`name/arity`) owned by the enclosing module.
///    - `@type` / `@typep` / `@opaque` emit `SymbolKind::TypeAlias` (`name` = type identifier).
///    - User-defined `@const_name value` (excluding [`RESERVED_ELIXIR_ATTRIBUTES`]) emit
///      `SymbolKind::Const` (deduplicated per enclosing module by name).
/// 5. **Lexical Directives**:
///    - `alias A.B.C` -> lexical `C -> A::B::C` + `imports` `A::B::C`.
///    - `alias A.B.C, as: D` -> lexical `D -> A::B::C` + `imports` `A::B::C`.
///    - `alias A.B.{C, D}` -> lexical `C -> A::B::C`, `D -> A::B::D` + `imports` for both.
///    - `import Mod` -> `imports` `Mod` + adds `Mod` to lexical unqualified imports.
///    - `import Mod, only: [f: 1, g: 2]` -> `imports` `Mod` + lexical function bindings
///      `f/1 -> Mod::f/1`, `g/2 -> Mod::g/2`.
///    - `require Mod` / `use Mod` (including `use Mod, opts`) -> `imports` `Mod`.
///    - `use ExUnit.Case` (with or without options) marks the enclosing module and its
///      children `is_test = true`.
///    - **Lexical scoping**: Sibling `defmodule` blocks in the same file MUST NOT share
///      aliases or imports. Nested `defmodule` (and `defprotocol` / `defimpl`) inherit the
///      parent scope's lexical `aliases`, `imported_functions`, and `unqualified_imports`
///      visible at their declaration site, while keeping `local_defs` and subsequent
///      sibling/parent mutations isolated. Directives (`alias`, `import`, `require`, `use`)
///      inside function bodies, ExUnit `test` / `setup` blocks, and nested expression blocks
///      (`do_block`, `stab_clause`, `block`, `after_block`, `else_block`, `rescue_block`,
///      `catch_block`) take effect in statement order within that block and MUST NOT leak
///      out to enclosing or subsequent functions/clauses.
/// 6. **Calls, Pipes, Captures, `__MODULE__`, Struct Literals**:
///    - Remote call `Mod.fun(a, b)` expands leading alias segment(s) lexically (e.g.
///      `alias MyApp.Accounts` + `Accounts.User.create(x)` -> `MyApp::Accounts::User::create/1`),
///      emitting `calls`.
///    - `__MODULE__.fun(a)` emits `calls` -> `<enclosing_module>::fun/1`.
///    - Pipe `x |> Mod.fun(y)` adds `+1` to RHS call arity (`Mod::fun/2`);
///      `x |> Mod.fun()` -> `Mod::fun/1`; `x |> Mod.fun` -> `Mod::fun/1`;
///      `x |> local(y)` -> `<resolved_local>::local/2`. Chained pipes
///      `x |> f() |> Mod.g(y)` add `+1` to each RHS independently.
///    - Local call `helper(a, b)` inside module `M`:
///      1. Local definition in `M` whose `min_arity..=max_arity` contains `2` ->
///         `M::helper/<max_arity>`.
///      2. Else explicit lexical `import ..., only: [helper: 2]` -> `<ImportedMod>::helper/2`.
///      3. Else if `M` has exactly one unqualified `import ImpMod` and `helper` is not an
///         Elixir special form / Kernel builtin, emit `ImpMod::helper/2`.
///      4. Else (ignoring Elixir control/special forms & test assertion macros) emit bare
///         `helper/2`.
///    - Captures: `&Mod.fun/2` emits `references` `<ResolvedMod>::fun/2`; `&local/1` emits
///      `references` `<resolved local/imported or bare local/1>`; `&Mod.fun(&1, y)` scans
///      the inner call as normal (`Mod::fun/2`).
///    - Struct literals `%User{...}` / `%MyApp.User{...}` emit `references` `<ResolvedMod>`;
///      `%__MODULE__{}` emits `references` `<enclosing_module>`.
/// 7. **ExUnit Tests**:
///    - `test "desc" do ... end` and `test "desc", ctx do ... end` emit
///      `SymbolKind::Function` with `is_test = true`,
///      `name = format_exunit_test_name(describe, desc)`, and
///      `qualified_name = qualify(scope, &name)`, scanning the body for `calls`/`references`.
///    - `describe "group" do ... end` descends with `describe = Some("group")`.
///    - `setup` / `setup_all` blocks scan their bodies for `calls`/`references` under the
///      enclosing module.
/// 8. **Determinism & Safety**: Repeated calls return identical [`ExtractedFile`]; never
///    panics on arbitrary input; zero `.unwrap()` / `.expect()` / `panic!` / direct I/O.
/// 9. **Static-Analysis Boundaries & Non-Goals**:
///    - Custom sigils (`~x"..."`) resolve as local/imported calls to `sigil_<x>/2` while
///      scanning embedded interpolations. Built-in Kernel sigils (`~c`, `~C`, `~D`, `~N`,
///      `~r`, `~R`, `~s`, `~S`, `~T`, `~U`, `~w`, `~W`) are suppressed unless locally defined
///      or explicitly imported.
///    - Intentional static-analysis non-goals: dynamic dispatch (`apply/2`, `apply/3`, or
///      variable module receivers), compile-time macro expansion / dynamically generated
///      `def`s / `@before_compile` hooks, and disambiguation across multiple overlapping
///      unrestricted `import` directives.
///    - Incremental sync maintains parity with fresh builds across symbol additions/deletions
///      and ID-preserving resolution-attribute transitions (`min_arity`, `is_macro`, `is_test`).
pub trait ElixirExtractor: Send + Sync {
    /// Parses `source` at repository-relative `rel_path` and extracts Elixir symbols and relations.
    fn extract_elixir_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile>;
}
