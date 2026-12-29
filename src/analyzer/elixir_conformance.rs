//! Implementation-independent BoDD Phase A conformance suite for
//! [`crate::analyzer::elixir_spec`].
//!
//! Every assertion traces directly to the [`ElixirExtractor`] contract in
//! `elixir_spec.rs`. Contains zero imports from `elixir.rs`, zero `todo!()`
//! placeholders, and zero `.unwrap()` / `.expect()` calls.

use crate::analyzer::elixir_spec::{
    decode_elixir_macro_entry, decode_elixir_min_arity_entry, decode_elixir_private_entry,
    decode_elixir_ref_hint_entry, encode_elixir_macro_entry, encode_elixir_min_arity_entry,
    encode_elixir_private_entry, encode_elixir_ref_hint_entry, format_elixir_arity_name,
    format_exunit_test_name, is_elixir_test_path, normalize_elixir_module_name,
    split_elixir_arity_name, ElixirExtractor, ELIXIR_EXTENSIONS, ELIXIR_LANGUAGE_ID,
};
use crate::error::CodeGraphenError;
use crate::model::{ExtractedFile, ExtractedSymbol, RelationTarget, SymbolKind};

pub(super) fn must_ok<T, E: std::fmt::Debug>(res: Result<T, E>, msg: &str) -> T {
    match res {
        Ok(v) => v,
        Err(err) => panic!("{msg}: {err:?}"),
    }
}

pub(super) fn find_sym<'a>(
    file: &'a ExtractedFile,
    kind: SymbolKind,
    qname: &str,
) -> &'a ExtractedSymbol {
    match file
        .symbols
        .iter()
        .find(|s| s.kind == kind && s.qualified_name == qname)
    {
        Some(sym) => sym,
        None => {
            let summary: Vec<String> = file
                .symbols
                .iter()
                .map(|s| format!("{}:{}", s.kind.as_str(), s.qualified_name))
                .collect();
            panic!(
                "missing symbol {}:{} in {} (found: {:?})",
                kind.as_str(),
                qname,
                file.rel_path,
                summary
            );
        }
    }
}

pub(super) fn count_sym(file: &ExtractedFile, kind: SymbolKind, qname: &str) -> usize {
    file.symbols
        .iter()
        .filter(|s| s.kind == kind && s.qualified_name == qname)
        .count()
}

pub(super) fn sym_ref_targets<'a>(
    file: &'a ExtractedFile,
    from_id: &str,
    rel_type: &str,
) -> Vec<&'a str> {
    file.relations
        .iter()
        .filter(|r| r.from_id == from_id && r.relation_type == rel_type)
        .filter_map(|r| match &r.target {
            RelationTarget::SymbolRef(t) => Some(t.name.as_str()),
            RelationTarget::LocalCell(_) => None,
        })
        .collect()
}

pub(super) fn contains_children<'a>(file: &'a ExtractedFile, owner_id: &str) -> Vec<&'a str> {
    file.relations
        .iter()
        .filter(|r| r.from_id == owner_id && r.relation_type == "contains")
        .filter_map(|r| match &r.target {
            RelationTarget::LocalCell(id) => Some(id.as_str()),
            RelationTarget::SymbolRef(_) => None,
        })
        .collect()
}

pub(super) fn assert_has_ref(file: &ExtractedFile, from_id: &str, rel_type: &str, target: &str) {
    let targets = sym_ref_targets(file, from_id, rel_type);
    assert!(
        targets.contains(&target),
        "expected {from_id} --{rel_type}--> {target}; got {targets:?}"
    );
}

pub(super) fn assert_no_ref(file: &ExtractedFile, from_id: &str, rel_type: &str, target: &str) {
    let targets = sym_ref_targets(file, from_id, rel_type);
    assert!(
        !targets.contains(&target),
        "did NOT expect {from_id} --{rel_type}--> {target}; got {targets:?}"
    );
}

/// Verifies pure spec helper functions and constants in `elixir_spec`.
pub fn contract_spec_helpers() {
    assert_eq!(ELIXIR_LANGUAGE_ID, "elixir");
    assert_eq!(ELIXIR_EXTENSIONS, &["ex", "exs"]);

    assert_eq!(format_elixir_arity_name("sum", 2), "sum/2");
    assert_eq!(format_elixir_arity_name("valid?", 1), "valid?/1");

    assert_eq!(split_elixir_arity_name("sum/2"), Some(("sum", 2)));
    assert_eq!(
        split_elixir_arity_name("MyApp::Math::sum/10"),
        Some(("MyApp::Math::sum", 10))
    );
    assert_eq!(split_elixir_arity_name("sum"), None);
    assert_eq!(split_elixir_arity_name("/1"), None);
    assert_eq!(split_elixir_arity_name("sum/"), None);
    assert_eq!(split_elixir_arity_name("sum/abc"), None);
    assert_eq!(split_elixir_arity_name("sum/-1"), None);
    assert_eq!(split_elixir_arity_name("a/b/3"), Some(("a/b", 3)));

    assert_eq!(normalize_elixir_module_name("Foo.Bar"), "Foo::Bar");
    assert_eq!(
        normalize_elixir_module_name("Elixir.Foo.Bar.Baz"),
        "Foo::Bar::Baz"
    );
    assert_eq!(normalize_elixir_module_name("  Foo . Bar  "), "Foo::Bar");
    assert_eq!(normalize_elixir_module_name(".Foo..Bar."), "Foo::Bar");

    assert!(is_elixir_test_path("test/my_app/user_test.exs"));
    assert!(is_elixir_test_path("apps/web/test/support/helper.ex"));
    assert!(is_elixir_test_path("foo_test.exs"));
    assert!(is_elixir_test_path("test\\user_test.exs"));
    assert!(!is_elixir_test_path("lib/my_app/user.ex"));
    assert!(!is_elixir_test_path("lib/my_app/testing.ex"));
    assert!(!is_elixir_test_path("mix.exs"));

    assert_eq!(
        format_exunit_test_name(None, "creates user"),
        "test:creates user"
    );
    assert_eq!(
        format_exunit_test_name(Some("  "), "  creates   user "),
        "test:creates user"
    );
    assert_eq!(
        format_exunit_test_name(Some("create/1"), "rejects empty"),
        "test:create/1: rejects empty"
    );

    let (k, v) = encode_elixir_min_arity_entry("sym:lib/a.ex:function:M::fetch/2", 1);
    assert_eq!(
        decode_elixir_min_arity_entry(&k, &v),
        Some(("sym:lib/a.ex:function:M::fetch/2", 1))
    );
    assert_eq!(decode_elixir_min_arity_entry("other", &v), None);
    assert_eq!(decode_elixir_min_arity_entry(&k, "1"), None);
    assert_eq!(
        decode_elixir_min_arity_entry(&k, "__elixir_min_arity__:abc"),
        None
    );
    assert_eq!(
        decode_elixir_min_arity_entry("__elixir_min_arity__:", &v),
        None
    );

    let (mk, mv) = encode_elixir_macro_entry("sym:lib/a.ex:function:M::mac/1");
    assert_eq!(
        decode_elixir_macro_entry(&mk, &mv),
        Some("sym:lib/a.ex:function:M::mac/1")
    );
    assert_eq!(decode_elixir_macro_entry("other", &mv), None);
    assert_eq!(decode_elixir_macro_entry(&mk, "wrong"), None);
    assert_eq!(decode_elixir_macro_entry("__elixir_macro__:", &mv), None);

    let (pk, pv) = encode_elixir_private_entry("sym:lib/a.ex:function:M::priv/1");
    assert_eq!(
        decode_elixir_private_entry(&pk, &pv),
        Some("sym:lib/a.ex:function:M::priv/1")
    );
    assert_eq!(decode_elixir_private_entry("other", &pv), None);
    assert_eq!(decode_elixir_private_entry(&pk, "wrong"), None);
    assert_eq!(
        decode_elixir_private_entry("__elixir_private__:", &pv),
        None
    );

    let (hk, hv) = encode_elixir_ref_hint_entry("fn:fetch");
    assert_eq!(decode_elixir_ref_hint_entry(&hk, &hv), Some("fn:fetch"));
    assert_eq!(decode_elixir_ref_hint_entry("other", &hv), None);
    assert_eq!(decode_elixir_ref_hint_entry(&hk, "wrong"), None);
    assert_eq!(
        decode_elixir_ref_hint_entry("__elixir_ref_hint__:", &hv),
        None
    );
}

/// Verifies empty/comment-only files succeed with only the root `File` symbol,
/// and syntax errors fail closed with `CodeGraphenError::Parse`.
pub fn contract_empty_and_syntax_error_fail_closed<E: ElixirExtractor>(ext: &E) {
    let empty = must_ok(ext.extract_elixir_file("lib/empty.ex", ""), "empty file");
    assert_eq!(empty.language, ELIXIR_LANGUAGE_ID);
    assert_eq!(empty.symbols.len(), 1);
    assert_eq!(empty.symbols[0].kind, SymbolKind::File);
    assert!(empty.relations.is_empty());

    let comments = must_ok(
        ext.extract_elixir_file("lib/comments.ex", "# just a comment\n# another\n"),
        "comments only",
    );
    assert_eq!(comments.symbols.len(), 1);
    assert_eq!(comments.symbols[0].kind, SymbolKind::File);

    let err = ext.extract_elixir_file("lib/broken.ex", "defmodule Broken do\n  def f( {{{\n");
    assert!(
        matches!(err, Err(CodeGraphenError::Parse { .. })),
        "expected Parse error for broken syntax, got {err:?}"
    );
}

/// Verifies top-level modules, nested modules, and `defstruct`/`defexception` structs.
pub fn contract_modules_nesting_and_structs<E: ElixirExtractor>(ext: &E) {
    let src = r#"defmodule MyApp.Outer do
  defmodule Inner do
    def ping, do: :pong
  end
end

defmodule MyApp.User do
  defstruct [:id, :name]
  def name(%__MODULE__{name: n}), do: n
end

defmodule MyApp.NotFoundError do
  defexception [:message]
end
"#;
    let file = must_ok(
        ext.extract_elixir_file("lib/models.ex", src),
        "extract models",
    );

    let outer = find_sym(&file, SymbolKind::Module, "MyApp::Outer");
    assert_eq!(outer.name, "Outer");

    let inner = find_sym(&file, SymbolKind::Module, "MyApp::Outer::Inner");
    assert_eq!(inner.name, "Inner");
    assert!(
        contains_children(&file, &outer.id).contains(&inner.id.as_str()),
        "Inner module must be contained by Outer"
    );

    let ping = find_sym(&file, SymbolKind::Function, "MyApp::Outer::Inner::ping/0");
    assert_eq!(ping.name, "ping/0");
    assert!(contains_children(&file, &inner.id).contains(&ping.id.as_str()));

    let user = find_sym(&file, SymbolKind::Struct, "MyApp::User");
    assert_eq!(user.name, "User");
    let user_name = find_sym(&file, SymbolKind::Function, "MyApp::User::name/1");
    assert_has_ref(&file, &user_name.id, "references", "MyApp::User");

    let exc = find_sym(&file, SymbolKind::Struct, "MyApp::NotFoundError");
    assert_eq!(exc.name, "NotFoundError");
}

/// Verifies arity separation (`sum/1` vs `sum/2`) and multi-clause merging.
pub fn contract_arity_separation_and_multi_clause_merging<E: ElixirExtractor>(ext: &E) {
    let src = r#"defmodule MyApp.Math do
  def sum(list) do
    sum(list, 0)
  end

  defp sum([], acc) do
    Helper.finish(acc)
  end

  defp sum([h | t], acc) do
    sum(t, h + acc)
  end

  def empty?([]), do: true
  def empty?(_), do: false
end
"#;
    let file = must_ok(ext.extract_elixir_file("lib/math.ex", src), "extract math");

    assert_eq!(
        count_sym(&file, SymbolKind::Function, "MyApp::Math::sum/1"),
        1
    );
    assert_eq!(
        count_sym(&file, SymbolKind::Function, "MyApp::Math::sum/2"),
        1
    );
    assert_eq!(
        count_sym(&file, SymbolKind::Function, "MyApp::Math::empty?/1"),
        1
    );

    let sum1 = find_sym(&file, SymbolKind::Function, "MyApp::Math::sum/1");
    let sum2 = find_sym(&file, SymbolKind::Function, "MyApp::Math::sum/2");
    assert_eq!(sum1.name, "sum/1");
    assert_eq!(sum2.name, "sum/2");
    assert_eq!(sum2.start_line, 6);
    assert_eq!(sum2.end_line, 12);
    assert!(sum2.signature.contains("defp sum([], acc)"));
    assert!(sum2.snippet.contains("Helper.finish(acc)"));
    assert!(sum2.snippet.contains("sum(t, h + acc)"));

    assert_has_ref(&file, &sum1.id, "calls", "MyApp::Math::sum/2");
    assert_has_ref(&file, &sum2.id, "calls", "Helper::finish/1");
    assert_has_ref(&file, &sum2.id, "calls", "MyApp::Math::sum/2");
}

/// Verifies default arguments, guards, and bodyless function heads.
pub fn contract_default_args_guards_and_bodyless_head<E: ElixirExtractor>(ext: &E) {
    let src = r#"defmodule MyApp.Client do
  def fetch(url, opts \\ [])

  def fetch(url, opts) when is_binary(url) do
    do_get(url, opts)
  end

  def run(url) do
    fetch(url)
  end

  defp do_get(url, opts), do: Http.get(url, opts)
  defp bang!(), do: :ok
end
"#;
    let file = must_ok(
        ext.extract_elixir_file("lib/client.ex", src),
        "extract client",
    );

    assert_eq!(
        count_sym(&file, SymbolKind::Function, "MyApp::Client::fetch/2"),
        1
    );
    assert_eq!(
        count_sym(&file, SymbolKind::Function, "MyApp::Client::fetch/1"),
        0
    );

    let fetch = find_sym(&file, SymbolKind::Function, "MyApp::Client::fetch/2");
    assert_eq!(fetch.start_line, 2);
    assert_eq!(fetch.end_line, 6);
    assert_has_ref(&file, &fetch.id, "calls", "MyApp::Client::do_get/2");

    let run = find_sym(&file, SymbolKind::Function, "MyApp::Client::run/1");
    assert_has_ref(&file, &run.id, "calls", "MyApp::Client::fetch/2");

    let bang = find_sym(&file, SymbolKind::Function, "MyApp::Client::bang!/0");
    assert_eq!(bang.name, "bang!/0");

    // Declared default arity metadata is recorded only for functions with defaults.
    let (fetch_key, fetch_val) = encode_elixir_min_arity_entry(&fetch.id, 1);
    assert_eq!(
        file.import_aliases.get(&fetch_key).map(String::as_str),
        Some(fetch_val.as_str()),
        "expected min_arity=1 entry for fetch/2 in {:?}",
        file.import_aliases
    );
    let do_get = find_sym(&file, SymbolKind::Function, "MyApp::Client::do_get/2");
    let (do_get_key, _) = encode_elixir_min_arity_entry(&do_get.id, 2);
    assert!(
        !file.import_aliases.contains_key(&do_get_key),
        "must not emit min_arity entry for non-default function do_get/2"
    );
}

/// Verifies `defmacro`, `defmacrop`, `defguard`, `defguardp`, and `defdelegate`.
pub fn contract_macros_guards_and_defdelegate<E: ElixirExtractor>(ext: &E) {
    let src = r#"defmodule MyApp.Facade do
  alias MyApp.Accounts.Users

  defmacro trace(expr), do: expr
  defmacrop secret(x), do: x
  defguard is_pos(n) when is_integer(n) and n > 0
  defguardp is_even(n) when rem(n, 2) == 0

  defdelegate create_user(attrs), to: Users
  defdelegate find_user(id), to: Users, as: :get_by_id
end
"#;
    let file = must_ok(
        ext.extract_elixir_file("lib/facade.ex", src),
        "extract facade",
    );

    let _trace = find_sym(&file, SymbolKind::Function, "MyApp::Facade::trace/1");
    let _secret = find_sym(&file, SymbolKind::Function, "MyApp::Facade::secret/1");
    let _pos = find_sym(&file, SymbolKind::Function, "MyApp::Facade::is_pos/1");
    let _even = find_sym(&file, SymbolKind::Function, "MyApp::Facade::is_even/1");

    let create = find_sym(&file, SymbolKind::Function, "MyApp::Facade::create_user/1");
    assert_has_ref(
        &file,
        &create.id,
        "calls",
        "MyApp::Accounts::Users::create_user/1",
    );

    let find = find_sym(&file, SymbolKind::Function, "MyApp::Facade::find_user/1");
    assert_has_ref(
        &file,
        &find.id,
        "calls",
        "MyApp::Accounts::Users::get_by_id/1",
    );
}

/// Verifies pipe (`|>`) +1 arity, function captures (`&Mod.f/n`), `__MODULE__`, and struct literals.
pub fn contract_pipes_captures_and_module_self_calls<E: ElixirExtractor>(ext: &E) {
    let src = r#"defmodule MyApp.Pipeline do
  alias MyApp.Accounts

  def run(input) do
    input
    |> normalize()
    |> Accounts.User.transform(:strict)
    |> finalize
  end

  def captures do
    {&Accounts.User.validate/2, &normalize/1, &Accounts.User.tag(&1, :ok)}
  end

  def make_self(val) do
    __MODULE__.wrap(val)
    __MODULE__.Worker.run(val)
    Factory.build().(val)
    %Accounts.User{name: val}
  end

  defp normalize(x), do: x
  defp finalize(x), do: x
  def wrap(x), do: x
end
"#;
    let file = must_ok(
        ext.extract_elixir_file("lib/pipeline.ex", src),
        "extract pipeline",
    );

    let run = find_sym(&file, SymbolKind::Function, "MyApp::Pipeline::run/1");
    assert_has_ref(&file, &run.id, "calls", "MyApp::Pipeline::normalize/1");
    assert_has_ref(
        &file,
        &run.id,
        "calls",
        "MyApp::Accounts::User::transform/2",
    );
    assert_has_ref(&file, &run.id, "calls", "MyApp::Pipeline::finalize/1");

    // `do`-blocks are separate keyword arguments in Elixir's AST, even after keyword args.
    let do_src = r#"defmodule MyApp.Tx do
  def run(id) do
    MyApp.Repo.transaction do
      id
    end
    MyApp.Repo.transaction(do: id)
    MyApp.Repo.transaction(timeout: 5000) do
      id
    end
    MyApp.Repo.with_lock(id) do
      id
    end
  end

  def send(msg), do: msg
  def call_local_send(pid, msg) do
    send(msg)
    send(pid, msg)
  end
end
"#;
    let do_file = must_ok(
        ext.extract_elixir_file("lib/tx.ex", do_src),
        "extract do blocks",
    );
    let tx_run = find_sym(&do_file, SymbolKind::Function, "MyApp::Tx::run/1");
    assert_has_ref(&do_file, &tx_run.id, "calls", "MyApp::Repo::transaction/1");
    assert_has_ref(&do_file, &tx_run.id, "calls", "MyApp::Repo::transaction/2");
    assert_no_ref(&do_file, &tx_run.id, "calls", "MyApp::Repo::transaction/0");
    assert_has_ref(&do_file, &tx_run.id, "calls", "MyApp::Repo::with_lock/2");

    let send_caller = find_sym(
        &do_file,
        SymbolKind::Function,
        "MyApp::Tx::call_local_send/2",
    );
    assert_has_ref(&do_file, &send_caller.id, "calls", "MyApp::Tx::send/1");
    assert_no_ref(&do_file, &send_caller.id, "calls", "send/2");

    let caps = find_sym(&file, SymbolKind::Function, "MyApp::Pipeline::captures/0");
    assert_has_ref(
        &file,
        &caps.id,
        "references",
        "MyApp::Accounts::User::validate/2",
    );
    assert_has_ref(
        &file,
        &caps.id,
        "references",
        "MyApp::Pipeline::normalize/1",
    );
    assert_has_ref(&file, &caps.id, "calls", "MyApp::Accounts::User::tag/2");

    let make = find_sym(&file, SymbolKind::Function, "MyApp::Pipeline::make_self/1");
    assert_has_ref(&file, &make.id, "calls", "MyApp::Pipeline::wrap/1");
    assert_has_ref(&file, &make.id, "calls", "MyApp::Pipeline::Worker::run/1");
    assert_has_ref(&file, &make.id, "calls", "Factory::build/0");
    assert_has_ref(&file, &make.id, "references", "MyApp::Accounts::User");
}

/// Verifies lexical `alias` (plain, `as:`, multi-alias), `import` (`only:` and single unqualified),
/// `require`, `use`, and strict isolation between sibling `defmodule` blocks.
/// Verifies lexical `alias` (plain, `as:`, multi-alias), `import` (`only:` and single unqualified),
/// `require`, `use`, and strict isolation between sibling `defmodule` blocks.
pub fn contract_lexical_aliases_imports_and_multi_module_isolation<E: ElixirExtractor>(ext: &E) {
    crate::analyzer::elixir_conformance_lexical_a::run(ext);
    crate::analyzer::elixir_conformance_lexical_b::run(ext);
    crate::analyzer::elixir_conformance_lexical_c::run(ext);
}

pub use crate::analyzer::elixir_conformance_extra::{
    contract_determinism_and_no_panic, contract_exunit_tests_and_describe_blocks,
    contract_protocols_impls_behaviours_and_attributes,
};
