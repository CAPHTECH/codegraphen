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
    ELIXIR_LOCAL_CALL_HINT, ELIXIR_ONLY_FUNCTIONS_HINT, ELIXIR_ONLY_MACROS_HINT,
};
use crate::error::CodeGraphenError;
use crate::model::{ExtractedFile, ExtractedSymbol, RelationTarget, SymbolKind};

fn must_ok<T, E: std::fmt::Debug>(res: Result<T, E>, msg: &str) -> T {
    match res {
        Ok(v) => v,
        Err(err) => panic!("{msg}: {err:?}"),
    }
}

fn find_sym<'a>(file: &'a ExtractedFile, kind: SymbolKind, qname: &str) -> &'a ExtractedSymbol {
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

fn count_sym(file: &ExtractedFile, kind: SymbolKind, qname: &str) -> usize {
    file.symbols
        .iter()
        .filter(|s| s.kind == kind && s.qualified_name == qname)
        .count()
}

fn sym_ref_targets<'a>(file: &'a ExtractedFile, from_id: &str, rel_type: &str) -> Vec<&'a str> {
    file.relations
        .iter()
        .filter(|r| r.from_id == from_id && r.relation_type == rel_type)
        .filter_map(|r| match &r.target {
            RelationTarget::SymbolRef(t) => Some(t.name.as_str()),
            RelationTarget::LocalCell(_) => None,
        })
        .collect()
}

fn contains_children<'a>(file: &'a ExtractedFile, owner_id: &str) -> Vec<&'a str> {
    file.relations
        .iter()
        .filter(|r| r.from_id == owner_id && r.relation_type == "contains")
        .filter_map(|r| match &r.target {
            RelationTarget::LocalCell(id) => Some(id.as_str()),
            RelationTarget::SymbolRef(_) => None,
        })
        .collect()
}

fn assert_has_ref(file: &ExtractedFile, from_id: &str, rel_type: &str, target: &str) {
    let targets = sym_ref_targets(file, from_id, rel_type);
    assert!(
        targets.contains(&target),
        "expected {from_id} --{rel_type}--> {target}; got {targets:?}"
    );
}

fn assert_no_ref(file: &ExtractedFile, from_id: &str, rel_type: &str, target: &str) {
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
pub fn contract_lexical_aliases_imports_and_multi_module_isolation<E: ElixirExtractor>(ext: &E) {
    let src = r#"defmodule MyApp.Alpha do
  alias MyApp.Billing.{Invoice, Payment}
  alias MyApp.Accounts.User, as: AccountUser
  import MyApp.Helpers, only: [fmt: 1]
  import MyApp.MathOps
  require Logger
  use MyApp.MacroKit, mode: :strict

  def run(x) do
    Invoice.send(x)
    Payment.charge(x)
    AccountUser.check(x)
    fmt(x)
    double(x)
    if x, do: x, else: nil
  end
end

defmodule MyApp.Beta do
  def run(x) do
    Invoice.send(x)
    fmt(x)
    double(x)
  end
end
"#;
    let file = must_ok(ext.extract_elixir_file("lib/iso.ex", src), "extract iso");

    let alpha_mod = find_sym(&file, SymbolKind::Module, "MyApp::Alpha");
    assert_has_ref(&file, &alpha_mod.id, "imports", "MyApp::Billing::Invoice");
    assert_has_ref(&file, &alpha_mod.id, "imports", "MyApp::Billing::Payment");
    assert_has_ref(&file, &alpha_mod.id, "imports", "MyApp::Accounts::User");
    assert_has_ref(&file, &alpha_mod.id, "imports", "MyApp::Helpers");
    assert_has_ref(&file, &alpha_mod.id, "imports", "MyApp::MathOps");
    assert_has_ref(&file, &alpha_mod.id, "imports", "Logger");
    assert_has_ref(&file, &alpha_mod.id, "imports", "MyApp::MacroKit");

    let alpha_run = find_sym(&file, SymbolKind::Function, "MyApp::Alpha::run/1");
    assert_has_ref(
        &file,
        &alpha_run.id,
        "calls",
        "MyApp::Billing::Invoice::send/1",
    );
    assert_has_ref(
        &file,
        &alpha_run.id,
        "calls",
        "MyApp::Billing::Payment::charge/1",
    );
    assert_has_ref(
        &file,
        &alpha_run.id,
        "calls",
        "MyApp::Accounts::User::check/1",
    );
    assert_has_ref(&file, &alpha_run.id, "calls", "MyApp::Helpers::fmt/1");
    assert_has_ref(&file, &alpha_run.id, "calls", "MyApp::MathOps::double/1");
    assert_no_ref(&file, &alpha_run.id, "calls", "if/2");
    assert_no_ref(&file, &alpha_run.id, "calls", "MyApp::MathOps::if/2");

    let beta_run = find_sym(&file, SymbolKind::Function, "MyApp::Beta::run/1");
    assert_has_ref(&file, &beta_run.id, "calls", "Invoice::send/1");
    assert_no_ref(
        &file,
        &beta_run.id,
        "calls",
        "MyApp::Billing::Invoice::send/1",
    );
    assert_has_ref(&file, &beta_run.id, "calls", "fmt/1");
    assert_no_ref(&file, &beta_run.id, "calls", "MyApp::Helpers::fmt/1");
    assert_has_ref(&file, &beta_run.id, "calls", "double/1");
    assert_no_ref(&file, &beta_run.id, "calls", "MyApp::MathOps::double/1");

    // Nested module inherits parent directives without leaking its own to parent or siblings.
    let nested_src = r#"defmodule MyApp.Parent do
  alias MyApp.Accounts.User

  defmodule Child do
    alias MyApp.Internal.Secret

    def go(x) do
      User.create(x)
      Secret.open(x)
    end
  end

  defmodule Child2 do
    def go(x) do
      User.create(x)
      Secret.open(x)
    end
  end

  def parent_fn(id, ok) do
    alias MyApp.Client, as: C
    import MyApp.Helpers, only: [fmt: 1]
    C.fetch(id)
    fmt(id)
    if ok do
      alias MyApp.Hidden, as: H
      H.go()
    end
    H.go()
  end

  def sibling_fn(id) do
    C.fetch(id)
    fmt(id)
    Secret.open(id)
  end
end
"#;
    let nested = must_ok(
        ext.extract_elixir_file("lib/nested.ex", nested_src),
        "extract nested",
    );
    let child_go = find_sym(&nested, SymbolKind::Function, "MyApp::Parent::Child::go/1");
    assert_has_ref(
        &nested,
        &child_go.id,
        "calls",
        "MyApp::Accounts::User::create/1",
    );
    assert_has_ref(
        &nested,
        &child_go.id,
        "calls",
        "MyApp::Internal::Secret::open/1",
    );

    let child2_go = find_sym(&nested, SymbolKind::Function, "MyApp::Parent::Child2::go/1");
    assert_has_ref(
        &nested,
        &child2_go.id,
        "calls",
        "MyApp::Accounts::User::create/1",
    );
    assert_has_ref(&nested, &child2_go.id, "calls", "Secret::open/1");
    assert_no_ref(
        &nested,
        &child2_go.id,
        "calls",
        "MyApp::Internal::Secret::open/1",
    );

    let parent_fn = find_sym(&nested, SymbolKind::Function, "MyApp::Parent::parent_fn/2");
    assert_has_ref(&nested, &parent_fn.id, "calls", "MyApp::Client::fetch/1");
    assert_has_ref(&nested, &parent_fn.id, "calls", "MyApp::Helpers::fmt/1");
    assert_has_ref(&nested, &parent_fn.id, "calls", "MyApp::Hidden::go/0");
    assert_has_ref(&nested, &parent_fn.id, "calls", "H::go/0");

    let sibling_fn = find_sym(&nested, SymbolKind::Function, "MyApp::Parent::sibling_fn/1");
    assert_has_ref(&nested, &sibling_fn.id, "calls", "C::fetch/1");
    assert_no_ref(&nested, &sibling_fn.id, "calls", "MyApp::Client::fetch/1");
    assert_has_ref(&nested, &sibling_fn.id, "calls", "fmt/1");
    assert_no_ref(&nested, &sibling_fn.id, "calls", "MyApp::Helpers::fmt/1");
    assert_has_ref(&nested, &sibling_fn.id, "calls", "Secret::open/1");
    assert_no_ref(
        &nested,
        &sibling_fn.id,
        "calls",
        "MyApp::Internal::Secret::open/1",
    );

    // Nested defmodule implicitly aliases itself in its enclosing module, while
    // `defmodule Elixir.Shared` defines the absolute top-level module without aliasing.
    let implicit_src = r#"defmodule MyApp.Outer do
  defmodule Inner do
    def run, do: :ok
  end

  defmodule __MODULE__.Child do
    def ping, do: :ok
  end

  defmodule Elixir.Shared do
    def run, do: :ok
  end

  def invoke do
    Inner.run()
    __MODULE__.Child.ping()
    Shared.run()
  end
end
"#;
    let implicit = must_ok(
        ext.extract_elixir_file("lib/implicit.ex", implicit_src),
        "extract implicit alias",
    );
    let _child = find_sym(&implicit, SymbolKind::Module, "MyApp::Outer::Child");
    assert_eq!(
        count_sym(
            &implicit,
            SymbolKind::Module,
            "MyApp::Outer::__MODULE__::Child"
        ),
        0
    );
    let _shared = find_sym(&implicit, SymbolKind::Module, "Shared");
    assert_eq!(
        count_sym(&implicit, SymbolKind::Module, "MyApp::Outer::Shared"),
        0
    );
    let invoke = find_sym(&implicit, SymbolKind::Function, "MyApp::Outer::invoke/0");
    assert_has_ref(&implicit, &invoke.id, "calls", "MyApp::Outer::Inner::run/0");
    assert_has_ref(
        &implicit,
        &invoke.id,
        "calls",
        "MyApp::Outer::Child::ping/0",
    );
    assert_has_ref(&implicit, &invoke.id, "calls", "Shared::run/0");
    assert_no_ref(
        &implicit,
        &invoke.id,
        "calls",
        "MyApp::Outer::Shared::run/0",
    );

    // Absolute `Elixir.` prefix bypasses aliases, function-level rescue/after stay isolated,
    // and `import ..., except:` retains non-excluded unqualified calls.
    let r3_src = r#"defmodule MyApp.Round3 do
  alias MyApp.String, as: String
  import MyApp.Helpers, except: [debug: 1]

  def root_vs_alias(v) do
    String.trim(v)
    Elixir.String.trim(v)
  end

  def branches do
    alias Foo.Bar
    Bar.ok()
  rescue
    _ -> Bar.err()
  after
    Bar.done()
  end

  def use_except_import(x) do
    format(x)
    debug(x)
    get_in(x, [:name])
    put_in(x, [:a], 1)
    update_in(x, [:a], &(&1 + 1))
  end
end
"#;
    let r3 = must_ok(
        ext.extract_elixir_file("lib/round3.ex", r3_src),
        "extract round3",
    );
    let root_vs_alias = find_sym(&r3, SymbolKind::Function, "MyApp::Round3::root_vs_alias/1");
    assert_has_ref(&r3, &root_vs_alias.id, "calls", "MyApp::String::trim/1");
    assert_has_ref(&r3, &root_vs_alias.id, "calls", "String::trim/1");

    let branches = find_sym(&r3, SymbolKind::Function, "MyApp::Round3::branches/0");
    assert_has_ref(&r3, &branches.id, "calls", "Foo::Bar::ok/0");
    assert_has_ref(&r3, &branches.id, "calls", "Bar::err/0");
    assert_no_ref(&r3, &branches.id, "calls", "Foo::Bar::err/0");
    assert_has_ref(&r3, &branches.id, "calls", "Bar::done/0");
    assert_no_ref(&r3, &branches.id, "calls", "Foo::Bar::done/0");

    let use_except = find_sym(
        &r3,
        SymbolKind::Function,
        "MyApp::Round3::use_except_import/1",
    );
    assert_has_ref(&r3, &use_except.id, "calls", "MyApp::Helpers::format/1");
    assert_has_ref(&r3, &use_except.id, "calls", "debug/1");
    assert_no_ref(&r3, &use_except.id, "calls", "MyApp::Helpers::debug/1");
    assert_no_ref(&r3, &use_except.id, "calls", "MyApp::Helpers::get_in/2");
    assert_no_ref(&r3, &use_except.id, "calls", "MyApp::Helpers::put_in/3");
    assert_no_ref(&r3, &use_except.id, "calls", "MyApp::Helpers::update_in/3");

    // Bare zero-arity calls resolve unless shadowed by a parameter, match, or generator binding.
    let zero_src = r#"defmodule MyApp.ZeroArity do
  defp helper, do: :ok
  def run, do: helper
  def shadow_param(helper), do: helper
  def shadow_assign do
    helper = 1
    helper
  end
  def rhs_before_bind do
    helper = helper
    helper
  end
end
"#;
    let zero = must_ok(
        ext.extract_elixir_file("lib/zero.ex", zero_src),
        "extract zero arity",
    );
    let run = find_sym(&zero, SymbolKind::Function, "MyApp::ZeroArity::run/0");
    assert_has_ref(&zero, &run.id, "calls", "MyApp::ZeroArity::helper/0");
    let shadow_param = find_sym(
        &zero,
        SymbolKind::Function,
        "MyApp::ZeroArity::shadow_param/1",
    );
    assert_no_ref(
        &zero,
        &shadow_param.id,
        "calls",
        "MyApp::ZeroArity::helper/0",
    );
    let shadow_assign = find_sym(
        &zero,
        SymbolKind::Function,
        "MyApp::ZeroArity::shadow_assign/0",
    );
    assert_no_ref(
        &zero,
        &shadow_assign.id,
        "calls",
        "MyApp::ZeroArity::helper/0",
    );
    let rhs_before_bind = find_sym(
        &zero,
        SymbolKind::Function,
        "MyApp::ZeroArity::rhs_before_bind/0",
    );
    assert_has_ref(
        &zero,
        &rhs_before_bind.id,
        "calls",
        "MyApp::ZeroArity::helper/0",
    );

    // Round-8 regressions: cond conditions, with/for scope isolation, keyword branch alias
    // isolation, and module attribute reads vs zero-arity functions.
    let r8_src = r#"defmodule MyApp.Round8 do
  @name "value"
  def name, do: @name
  defp status, do: :ok
  defp fetch, do: {:ok, :ready}

  def check_cond(user) do
    cond do
      MyApp.Accounts.active?(user) -> :ok
      true -> :error
    end
  end

  def check_with do
    with {:ok, status} <- fetch() do
      status
    end
    status
  end

  def check_kw_branch(enabled) do
    if enabled, do: alias(MyApp.Accounts)
    Accounts.fetch()
  end
end
"#;
    let r8 = must_ok(
        ext.extract_elixir_file("lib/round8.ex", r8_src),
        "extract round8",
    );
    let attr_fn = find_sym(&r8, SymbolKind::Function, "MyApp::Round8::name/0");
    assert_no_ref(&r8, &attr_fn.id, "calls", "MyApp::Round8::name/0");

    let cond_fn = find_sym(&r8, SymbolKind::Function, "MyApp::Round8::check_cond/1");
    assert_has_ref(&r8, &cond_fn.id, "calls", "MyApp::Accounts::active?/1");

    let with_fn = find_sym(&r8, SymbolKind::Function, "MyApp::Round8::check_with/0");
    assert_has_ref(&r8, &with_fn.id, "calls", "MyApp::Round8::fetch/0");
    assert_has_ref(&r8, &with_fn.id, "calls", "MyApp::Round8::status/0");

    let kw_fn = find_sym(
        &r8,
        SymbolKind::Function,
        "MyApp::Round8::check_kw_branch/1",
    );
    assert_has_ref(&r8, &kw_fn.id, "calls", "Accounts::fetch/0");
    assert_no_ref(&r8, &kw_fn.id, "calls", "MyApp::Accounts::fetch/0");

    // Round-9 regressions: map_content patterns, import replacement, quoted AST vs unquote,
    // and bare zero-arity calls from a single unqualified import.
    let r9_src = r#"defmodule MyApp.Round9 do
  import MyApp.Helpers
  import MyApp.Helpers, only: [foo: 1, current_user: 0]

  defp helper, do: 1

  def map_bind(%{value: helper}), do: helper
  def map_struct(%{inner: %MyApp.Inner{id: x}}), do: x

  def reimport_check(x) do
    foo(x)
    bar(x)
  end

  def build_quote do
    quote do
      MyApp.Client.fetch(unquote(compute()))
    end
  end

  def build_bind_quoted do
    quote bind_quoted: [v: compute()] do
      MyApp.Client.fetch(v)
    end
  end
end

defmodule MyApp.Round9Unqual do
  import MyApp.Helpers
  def run, do: current_user
  def shadowed(%{u: current_user}), do: current_user
end
"#;
    let r9 = must_ok(
        ext.extract_elixir_file("lib/round9.ex", r9_src),
        "extract round9",
    );
    let map_bind = find_sym(&r9, SymbolKind::Function, "MyApp::Round9::map_bind/1");
    assert_no_ref(&r9, &map_bind.id, "calls", "MyApp::Round9::helper/0");

    let map_struct = find_sym(&r9, SymbolKind::Function, "MyApp::Round9::map_struct/1");
    assert_has_ref(&r9, &map_struct.id, "references", "MyApp::Inner");

    let reimport = find_sym(&r9, SymbolKind::Function, "MyApp::Round9::reimport_check/1");
    assert_has_ref(&r9, &reimport.id, "calls", "MyApp::Helpers::foo/1");
    assert_has_ref(&r9, &reimport.id, "calls", "bar/1");
    assert_no_ref(&r9, &reimport.id, "calls", "MyApp::Helpers::bar/1");

    let build_quote = find_sym(&r9, SymbolKind::Function, "MyApp::Round9::build_quote/0");
    assert_has_ref(&r9, &build_quote.id, "calls", "compute/0");
    assert_no_ref(&r9, &build_quote.id, "calls", "MyApp::Client::fetch/1");

    let build_bq = find_sym(
        &r9,
        SymbolKind::Function,
        "MyApp::Round9::build_bind_quoted/0",
    );
    assert_has_ref(&r9, &build_bq.id, "calls", "compute/0");
    assert_no_ref(&r9, &build_bq.id, "calls", "MyApp::Client::fetch/1");

    let unqual_run = find_sym(&r9, SymbolKind::Function, "MyApp::Round9Unqual::run/0");
    assert_has_ref(
        &r9,
        &unqual_run.id,
        "calls",
        "MyApp::Helpers::current_user/0",
    );
    let unqual_shadow = find_sym(&r9, SymbolKind::Function, "MyApp::Round9Unqual::shadowed/1");
    assert_no_ref(
        &r9,
        &unqual_shadow.id,
        "calls",
        "MyApp::Helpers::current_user/0",
    );

    // Round 10: nested defprotocol implicit alias, `import only:` narrowed by `except:`,
    // and `receive ... after timeout_expr -> body`.
    let r10_src = r#"defmodule MyApp.NestProto do
  defprotocol Renderer do
    def render(item)
  end

  defimpl Renderer, for: MyApp.Item do
    def render(item), do: item
  end
end

defmodule MyApp.Round10Import do
  import MyApp.Helpers, only: [foo: 1, bar: 1]
  import MyApp.Helpers, except: [foo: 1]

  def call_all(x) do
    foo(x)
    bar(x)
    baz(x)
  end
end

defmodule MyApp.Round10Receive do
  def wait do
    receive do
      _ -> :ok
    after
      MyApp.Timeouts.wait_ms() -> :timeout
    end
  end
end
"#;
    let r10 = must_ok(
        ext.extract_elixir_file("lib/round10.ex", r10_src),
        "extract round10",
    );
    let nest_proto = find_sym(&r10, SymbolKind::Module, "MyApp::NestProto");
    assert_has_ref(
        &r10,
        &nest_proto.id,
        "implements",
        "MyApp::NestProto::Renderer",
    );
    let r10_impl_fn = find_sym(
        &r10,
        SymbolKind::Method,
        "MyApp::Item[MyApp.NestProto.Renderer]::render/1",
    );
    assert_has_ref(
        &r10,
        &r10_impl_fn.id,
        "implements_method",
        "MyApp::NestProto::Renderer::render/1",
    );

    let r10_call_all = find_sym(
        &r10,
        SymbolKind::Function,
        "MyApp::Round10Import::call_all/1",
    );
    assert_has_ref(&r10, &r10_call_all.id, "calls", "MyApp::Helpers::bar/1");
    assert_has_ref(&r10, &r10_call_all.id, "calls", "foo/1");
    assert_no_ref(&r10, &r10_call_all.id, "calls", "MyApp::Helpers::foo/1");
    assert_has_ref(&r10, &r10_call_all.id, "calls", "baz/1");
    assert_no_ref(&r10, &r10_call_all.id, "calls", "MyApp::Helpers::baz/1");

    let r10_wait = find_sym(&r10, SymbolKind::Function, "MyApp::Round10Receive::wait/0");
    assert_has_ref(&r10, &r10_wait.id, "calls", "MyApp::Timeouts::wait_ms/0");

    // Round 11: guarded clause binding order, typed bitstring patterns (`::`),
    // `import only: :functions` / `:macros` / `:sigils`, macro marker metadata,
    // and lexical alias resolution when detecting `use ExUnit.Case`.
    let r11_src = r#"defmodule MyApp.Round11Guards do
  defp value, do: 0
  defp a, do: 0
  defp payload, do: ""
  defp rest, do: ""
  defp binary, do: :bin

  def case_guard(x) do
    case x do
      value when is_integer(value) -> value
      _ -> :other
    end
  end

  def anon_guard do
    fn a, b when is_integer(a) -> b end
  end

  def bin_param(<<payload::binary, rest::bitstring>>) do
    {payload, rest, binary()}
  end

  def bin_match(data) do
    <<payload::binary>> = data
    payload
  end
end

defmodule MyApp.Round11ImportFns do
  import MyApp.Helpers, only: :functions
  import MyApp.Helpers, except: [debug: 1]

  def run(x) do
    foo(x)
    debug(x)
  end
end

defmodule MyApp.Round11ImportMacros do
  import MyApp.Helpers, only: :macros

  def run(x), do: mac(x)
  def cap, do: &helper/1
end

defmodule MyApp.Round11ImportSigils do
  import MyApp.Sigils, only: :sigils

  def run(x) do
    sigil_p(x, [])
    other(x)
  end
end

defmodule MyApp.Round11MacroDefs do
  defmacro my_mac(x), do: x
  def my_fn(x), do: x
end

defmodule MyApp.Round11AliasExUnit do
  alias ExUnit.Case, as: Case
  use Case

  def helper, do: :ok
  test "works", do: assert(helper() == :ok)
end

defmodule MyApp.Round11MultiAliasExUnit do
  alias ExUnit.{Case, DocTest}
  use Case

  def helper, do: :ok
end

defmodule MyApp.Round11ShadowedExUnit do
  alias MyApp.ExUnit, as: ExUnit
  use ExUnit.Case

  def helper, do: :ok
end
"#;
    let r11 = must_ok(
        ext.extract_elixir_file("lib/round11.ex", r11_src),
        "extract round11",
    );

    let case_guard = find_sym(
        &r11,
        SymbolKind::Function,
        "MyApp::Round11Guards::case_guard/1",
    );
    assert_no_ref(
        &r11,
        &case_guard.id,
        "calls",
        "MyApp::Round11Guards::value/0",
    );
    let anon_guard = find_sym(
        &r11,
        SymbolKind::Function,
        "MyApp::Round11Guards::anon_guard/0",
    );
    assert_no_ref(&r11, &anon_guard.id, "calls", "MyApp::Round11Guards::a/0");

    let bin_param = find_sym(
        &r11,
        SymbolKind::Function,
        "MyApp::Round11Guards::bin_param/1",
    );
    assert_no_ref(
        &r11,
        &bin_param.id,
        "calls",
        "MyApp::Round11Guards::payload/0",
    );
    assert_no_ref(&r11, &bin_param.id, "calls", "MyApp::Round11Guards::rest/0");
    assert_has_ref(
        &r11,
        &bin_param.id,
        "calls",
        "MyApp::Round11Guards::binary/0",
    );
    let bin_match = find_sym(
        &r11,
        SymbolKind::Function,
        "MyApp::Round11Guards::bin_match/1",
    );
    assert_no_ref(
        &r11,
        &bin_match.id,
        "calls",
        "MyApp::Round11Guards::payload/0",
    );

    let imp_fns = find_sym(&r11, SymbolKind::Function, "MyApp::Round11ImportFns::run/1");
    assert!(
        r11.relations.iter().any(|r| {
            r.from_id == imp_fns.id
                && r.relation_type == "calls"
                && matches!(
                    &r.target,
                    RelationTarget::SymbolRef(t)
                        if t.name == "MyApp::Helpers::foo/1"
                            && t.owner_type.as_deref() == Some(ELIXIR_ONLY_FUNCTIONS_HINT)
                )
        }),
        "expected only: :functions call with owner_type hint"
    );
    assert_has_ref(&r11, &imp_fns.id, "calls", "debug/1");
    assert_no_ref(&r11, &imp_fns.id, "calls", "MyApp::Helpers::debug/1");

    let imp_mac = find_sym(
        &r11,
        SymbolKind::Function,
        "MyApp::Round11ImportMacros::run/1",
    );
    assert!(
        r11.relations.iter().any(|r| {
            r.from_id == imp_mac.id
                && r.relation_type == "calls"
                && matches!(
                    &r.target,
                    RelationTarget::SymbolRef(t)
                        if t.name == "MyApp::Helpers::mac/1"
                            && t.owner_type.as_deref() == Some(ELIXIR_ONLY_MACROS_HINT)
                )
        }),
        "expected only: :macros call with owner_type hint"
    );
    let imp_cap = find_sym(
        &r11,
        SymbolKind::Function,
        "MyApp::Round11ImportMacros::cap/0",
    );
    assert_has_ref(&r11, &imp_cap.id, "references", "helper/1");
    assert_no_ref(&r11, &imp_cap.id, "references", "MyApp::Helpers::helper/1");

    let imp_sig = find_sym(
        &r11,
        SymbolKind::Function,
        "MyApp::Round11ImportSigils::run/1",
    );
    assert_has_ref(&r11, &imp_sig.id, "calls", "MyApp::Sigils::sigil_p/2");
    assert_has_ref(&r11, &imp_sig.id, "calls", "other/1");
    assert_no_ref(&r11, &imp_sig.id, "calls", "MyApp::Sigils::other/1");

    let mac_def = find_sym(
        &r11,
        SymbolKind::Function,
        "MyApp::Round11MacroDefs::my_mac/1",
    );
    let fn_def = find_sym(
        &r11,
        SymbolKind::Function,
        "MyApp::Round11MacroDefs::my_fn/1",
    );
    let (mac_k, mac_v) = encode_elixir_macro_entry(&mac_def.id);
    assert_eq!(
        r11.import_aliases.get(&mac_k).map(String::as_str),
        Some(mac_v.as_str())
    );
    let (fn_k, _) = encode_elixir_macro_entry(&fn_def.id);
    assert!(!r11.import_aliases.contains_key(&fn_k));

    let alias_eu = find_sym(&r11, SymbolKind::Module, "MyApp::Round11AliasExUnit");
    assert!(alias_eu.is_test);
    let alias_eu_helper = find_sym(
        &r11,
        SymbolKind::Function,
        "MyApp::Round11AliasExUnit::helper/0",
    );
    assert!(alias_eu_helper.is_test);
    let alias_eu_test = find_sym(
        &r11,
        SymbolKind::Function,
        "MyApp::Round11AliasExUnit::test:works",
    );
    assert!(alias_eu_test.is_test);

    let multi_eu = find_sym(&r11, SymbolKind::Module, "MyApp::Round11MultiAliasExUnit");
    assert!(multi_eu.is_test);
    let multi_eu_helper = find_sym(
        &r11,
        SymbolKind::Function,
        "MyApp::Round11MultiAliasExUnit::helper/0",
    );
    assert!(multi_eu_helper.is_test);

    let shadowed_eu = find_sym(&r11, SymbolKind::Module, "MyApp::Round11ShadowedExUnit");
    assert!(!shadowed_eu.is_test);
    let shadowed_eu_helper = find_sym(
        &r11,
        SymbolKind::Function,
        "MyApp::Round11ShadowedExUnit::helper/0",
    );
    assert!(!shadowed_eu_helper.is_test);

    // Round 12 / systematic cleanup: map association (`=>`), list prefix (`++`), range (`..//`),
    // parenthesized patterns, `@attr` patterns, bare pipe precedence, and custom/Kernel sigils.
    let r12_src = r#"defmodule MyApp.Round12Patterns do
  @tag :v1
  defp user, do: :u
  defp n, do: :n
  defp a, do: :a
  defp tail, do: :t
  defp first, do: 0
  defp last, do: 1
  defp step, do: 1
  defp rec, do: :r
  defp id, do: 0
  defp tag, do: :tag

  def map_assoc(%{"user" => user, "inner" => %MyApp.Inner{name: n}}), do: {user, n}
  def list_prefix([a] ++ tail), do: {a, tail}
  def range_pat(first..last//step), do: {first, last, step}
  def paren_pat((%MyApp.Inner{id: id} = rec)), do: {id, rec}
  def attr_pat(@tag), do: tag
end

defmodule MyApp.Round12PipeLocal do
  defp inspect(v), do: v
  def bare(v), do: v |> inspect
  def parens(v), do: v |> inspect()
end

defmodule MyApp.Round12PipeImport do
  import MyApp.Fmt, only: [inspect: 1]
  def bare(v), do: v |> inspect
  def parens(v), do: v |> inspect()
end

defmodule MyApp.Round12Sigils do
  import MyApp.Sigils, only: :sigils

  defp user_id, do: 1
  def use_custom, do: ~p"/users/#{user_id()}"
  def use_kernel, do: ~r/foo/
end

defmodule MyApp.Round12KernelSigil do
  import MyApp.Helpers
  def use_kernel, do: ~r/foo/
end

defmodule MyApp.Round12LocalRegexSigil do
  def sigil_r(text, _mods), do: text
  def run, do: ~r/foo/
end
"#;
    let r12 = must_ok(
        ext.extract_elixir_file("lib/round12.ex", r12_src),
        "extract round12",
    );

    let map_assoc = find_sym(
        &r12,
        SymbolKind::Function,
        "MyApp::Round12Patterns::map_assoc/1",
    );
    assert_no_ref(
        &r12,
        &map_assoc.id,
        "calls",
        "MyApp::Round12Patterns::user/0",
    );
    assert_no_ref(&r12, &map_assoc.id, "calls", "MyApp::Round12Patterns::n/0");
    assert_has_ref(&r12, &map_assoc.id, "references", "MyApp::Inner");

    let list_prefix = find_sym(
        &r12,
        SymbolKind::Function,
        "MyApp::Round12Patterns::list_prefix/1",
    );
    assert_no_ref(
        &r12,
        &list_prefix.id,
        "calls",
        "MyApp::Round12Patterns::a/0",
    );
    assert_no_ref(
        &r12,
        &list_prefix.id,
        "calls",
        "MyApp::Round12Patterns::tail/0",
    );

    let range_pat = find_sym(
        &r12,
        SymbolKind::Function,
        "MyApp::Round12Patterns::range_pat/1",
    );
    assert_no_ref(
        &r12,
        &range_pat.id,
        "calls",
        "MyApp::Round12Patterns::first/0",
    );
    assert_no_ref(
        &r12,
        &range_pat.id,
        "calls",
        "MyApp::Round12Patterns::last/0",
    );
    assert_no_ref(
        &r12,
        &range_pat.id,
        "calls",
        "MyApp::Round12Patterns::step/0",
    );

    let paren_pat = find_sym(
        &r12,
        SymbolKind::Function,
        "MyApp::Round12Patterns::paren_pat/1",
    );
    assert_no_ref(&r12, &paren_pat.id, "calls", "MyApp::Round12Patterns::id/0");
    assert_no_ref(
        &r12,
        &paren_pat.id,
        "calls",
        "MyApp::Round12Patterns::rec/0",
    );
    assert_has_ref(&r12, &paren_pat.id, "references", "MyApp::Inner");

    let attr_pat = find_sym(
        &r12,
        SymbolKind::Function,
        "MyApp::Round12Patterns::attr_pat/1",
    );
    assert_has_ref(&r12, &attr_pat.id, "calls", "MyApp::Round12Patterns::tag/0");

    let pipe_local_bare = find_sym(
        &r12,
        SymbolKind::Function,
        "MyApp::Round12PipeLocal::bare/1",
    );
    let pipe_local_parens = find_sym(
        &r12,
        SymbolKind::Function,
        "MyApp::Round12PipeLocal::parens/1",
    );
    assert_has_ref(
        &r12,
        &pipe_local_bare.id,
        "calls",
        "MyApp::Round12PipeLocal::inspect/1",
    );
    assert_has_ref(
        &r12,
        &pipe_local_parens.id,
        "calls",
        "MyApp::Round12PipeLocal::inspect/1",
    );

    let pipe_imp_bare = find_sym(
        &r12,
        SymbolKind::Function,
        "MyApp::Round12PipeImport::bare/1",
    );
    let pipe_imp_parens = find_sym(
        &r12,
        SymbolKind::Function,
        "MyApp::Round12PipeImport::parens/1",
    );
    assert_has_ref(&r12, &pipe_imp_bare.id, "calls", "MyApp::Fmt::inspect/1");
    assert_has_ref(&r12, &pipe_imp_parens.id, "calls", "MyApp::Fmt::inspect/1");

    let use_custom = find_sym(
        &r12,
        SymbolKind::Function,
        "MyApp::Round12Sigils::use_custom/0",
    );
    assert_has_ref(&r12, &use_custom.id, "calls", "MyApp::Sigils::sigil_p/2");
    assert_has_ref(
        &r12,
        &use_custom.id,
        "calls",
        "MyApp::Round12Sigils::user_id/0",
    );
    let use_kernel = find_sym(
        &r12,
        SymbolKind::Function,
        "MyApp::Round12Sigils::use_kernel/0",
    );
    assert_no_ref(&r12, &use_kernel.id, "calls", "MyApp::Sigils::sigil_r/2");

    let use_kernel_all = find_sym(
        &r12,
        SymbolKind::Function,
        "MyApp::Round12KernelSigil::use_kernel/0",
    );
    assert_no_ref(
        &r12,
        &use_kernel_all.id,
        "calls",
        "MyApp::Helpers::sigil_r/2",
    );

    let local_regex = find_sym(
        &r12,
        SymbolKind::Function,
        "MyApp::Round12LocalRegexSigil::run/0",
    );
    assert_has_ref(
        &r12,
        &local_regex.id,
        "calls",
        "MyApp::Round12LocalRegexSigil::sigil_r/2",
    );

    // Round 13: operator definitions/expressions/captures and `quote unquote: false` / `bind_quoted`.
    let r13_src = r#"defmodule MyApp.Round13Ops do
  def left ~> right, do: MyApp.Helpers.combine(left, right)
  def ~~~x, do: MyApp.Helpers.invert(x)
  def a + b, do: MyApp.Helpers.add(a, b)

  def use_ops(a, b, x) do
    a ~> b
    ~~~x
    a + b
    MyApp.Ops.~>(a, b)
    {&MyApp.Ops.~>/2, &~>/2}
  end
end

defmodule MyApp.Round13NoOverride do
  def plain_add, do: 1 + 2
end

defmodule MyApp.Round13Quotes do
  def q_disabled do
    quote unquote: false do
      unquote(MyApp.Helpers.run())
    end
  end

  def q_bind_quoted do
    quote bind_quoted: [v: MyApp.Helpers.compute()] do
      unquote(MyApp.Helpers.run())
    end
  end

  def q_nested_inner_disabled do
    quote do
      quote unquote: false do
        unquote(MyApp.Helpers.run())
      end
    end
  end

  def q_nested_outer_disabled do
    quote unquote: false do
      quote do
        unquote(MyApp.Helpers.run())
      end
    end
  end
end
"#;
    let r13 = must_ok(
        ext.extract_elixir_file("lib/round13.ex", r13_src),
        "extract round13",
    );

    let op_combine = find_sym(&r13, SymbolKind::Function, "MyApp::Round13Ops::~>/2");
    assert_has_ref(&r13, &op_combine.id, "calls", "MyApp::Helpers::combine/2");
    let op_invert = find_sym(&r13, SymbolKind::Function, "MyApp::Round13Ops::~~~/1");
    assert_has_ref(&r13, &op_invert.id, "calls", "MyApp::Helpers::invert/1");
    let op_add = find_sym(&r13, SymbolKind::Function, "MyApp::Round13Ops::+/2");
    assert_has_ref(&r13, &op_add.id, "calls", "MyApp::Helpers::add/2");

    let use_ops = find_sym(&r13, SymbolKind::Function, "MyApp::Round13Ops::use_ops/3");
    assert_has_ref(&r13, &use_ops.id, "calls", "MyApp::Round13Ops::~>/2");
    assert_has_ref(&r13, &use_ops.id, "calls", "MyApp::Round13Ops::~~~/1");
    assert_has_ref(&r13, &use_ops.id, "calls", "MyApp::Round13Ops::+/2");
    assert_has_ref(&r13, &use_ops.id, "calls", "MyApp::Ops::~>/2");
    assert_has_ref(&r13, &use_ops.id, "references", "MyApp::Ops::~>/2");
    assert_has_ref(&r13, &use_ops.id, "references", "MyApp::Round13Ops::~>/2");

    let plain_add = find_sym(
        &r13,
        SymbolKind::Function,
        "MyApp::Round13NoOverride::plain_add/0",
    );
    assert_no_ref(&r13, &plain_add.id, "calls", "+/2");

    let q_disabled = find_sym(
        &r13,
        SymbolKind::Function,
        "MyApp::Round13Quotes::q_disabled/0",
    );
    assert_no_ref(&r13, &q_disabled.id, "calls", "MyApp::Helpers::run/0");

    let q_bind_quoted = find_sym(
        &r13,
        SymbolKind::Function,
        "MyApp::Round13Quotes::q_bind_quoted/0",
    );
    assert_has_ref(
        &r13,
        &q_bind_quoted.id,
        "calls",
        "MyApp::Helpers::compute/0",
    );
    assert_no_ref(&r13, &q_bind_quoted.id, "calls", "MyApp::Helpers::run/0");

    let q_nested_inner_disabled = find_sym(
        &r13,
        SymbolKind::Function,
        "MyApp::Round13Quotes::q_nested_inner_disabled/0",
    );
    assert_has_ref(
        &r13,
        &q_nested_inner_disabled.id,
        "calls",
        "MyApp::Helpers::run/0",
    );

    let q_nested_outer_disabled = find_sym(
        &r13,
        SymbolKind::Function,
        "MyApp::Round13Quotes::q_nested_outer_disabled/0",
    );
    assert_no_ref(
        &r13,
        &q_nested_outer_disabled.id,
        "calls",
        "MyApp::Helpers::run/0",
    );

    // Round 14: grouped `import`/`require`, explicit `unquote: true` with `bind_quoted:`,
    // and `import Kernel, except: [...]` not blocking unrestricted application imports.
    let r14_src = r#"defmodule MyApp.Round14Grouped do
  import MyApp.{Helpers, Validators}
  require MyApp.{Logger, Metrics}

  def run(x), do: foo(x)
end

defmodule MyApp.Round14GroupedSingle do
  import MyApp.{OnlyOne}

  def call_one(x), do: run(x)
end

defmodule MyApp.Round14BindQuotedOverride do
  def first_order do
    quote bind_quoted: [x: MyApp.Helpers.compute()], unquote: true do
      unquote(MyApp.Helpers.build())
    end
  end

  def second_order do
    quote unquote: true, bind_quoted: [x: MyApp.Helpers.compute()] do
      unquote(MyApp.Helpers.build())
    end
  end
end

defmodule MyApp.Round14KernelExcept do
  import Kernel, except: [length: 1]
  import MyApp.Helpers

  def go(x) do
    custom_helper(x)
    length(x)
  end
end
"#;
    let r14 = must_ok(
        ext.extract_elixir_file("lib/round14.ex", r14_src),
        "extract round14",
    );

    let r14_grouped = find_sym(&r14, SymbolKind::Module, "MyApp::Round14Grouped");
    assert_has_ref(&r14, &r14_grouped.id, "imports", "MyApp::Helpers");
    assert_has_ref(&r14, &r14_grouped.id, "imports", "MyApp::Validators");
    assert_has_ref(&r14, &r14_grouped.id, "imports", "MyApp::Logger");
    assert_has_ref(&r14, &r14_grouped.id, "imports", "MyApp::Metrics");
    assert_no_ref(
        &r14,
        &r14_grouped.id,
        "imports",
        "MyApp::{Helpers, Validators}",
    );
    let r14_grouped_run = find_sym(&r14, SymbolKind::Function, "MyApp::Round14Grouped::run/1");
    assert_has_ref(&r14, &r14_grouped_run.id, "calls", "foo/1");
    assert_no_ref(&r14, &r14_grouped_run.id, "calls", "MyApp::Helpers::foo/1");

    let r14_single = find_sym(&r14, SymbolKind::Module, "MyApp::Round14GroupedSingle");
    assert_has_ref(&r14, &r14_single.id, "imports", "MyApp::OnlyOne");
    let r14_call_one = find_sym(
        &r14,
        SymbolKind::Function,
        "MyApp::Round14GroupedSingle::call_one/1",
    );
    assert_has_ref(&r14, &r14_call_one.id, "calls", "MyApp::OnlyOne::run/1");

    for fn_qname in [
        "MyApp::Round14BindQuotedOverride::first_order/0",
        "MyApp::Round14BindQuotedOverride::second_order/0",
    ] {
        let sym = find_sym(&r14, SymbolKind::Function, fn_qname);
        assert_has_ref(&r14, &sym.id, "calls", "MyApp::Helpers::compute/0");
        assert_has_ref(&r14, &sym.id, "calls", "MyApp::Helpers::build/0");
    }

    let r14_k_go = find_sym(
        &r14,
        SymbolKind::Function,
        "MyApp::Round14KernelExcept::go/1",
    );
    assert_has_ref(
        &r14,
        &r14_k_go.id,
        "calls",
        "MyApp::Helpers::custom_helper/1",
    );
    assert_has_ref(&r14, &r14_k_go.id, "calls", "MyApp::Helpers::length/1");

    // Round 15: bitstring construction specifiers, `import Kernel, only: [...]`,
    // and `require ExUnit.Case, as: Case` during ExUnit classification.
    let r15_src = r#"defmodule MyApp.Round15Bitstring do
  defp binary, do: :b
  defp get_len, do: 4

  def build(payload, x, y) do
    <<payload::binary, x::size(8), y::binary-size(get_len())-unit(8)>>
  end
end

defmodule MyApp.Round15KernelOnly do
  import Kernel, only: [def: 2]
  import MyApp.Helpers

  def go(xs) do
    case xs do
      _ -> length(xs)
    end
  end
end

defmodule MyApp.Round15RequireExUnit do
  require ExUnit.Case, as: Case
  use Case

  def helper, do: :ok
end
"#;
    let r15 = must_ok(
        ext.extract_elixir_file("lib/round15.ex", r15_src),
        "extract round15",
    );

    let r15_build = find_sym(
        &r15,
        SymbolKind::Function,
        "MyApp::Round15Bitstring::build/3",
    );
    assert_has_ref(
        &r15,
        &r15_build.id,
        "calls",
        "MyApp::Round15Bitstring::get_len/0",
    );
    assert_no_ref(
        &r15,
        &r15_build.id,
        "calls",
        "MyApp::Round15Bitstring::binary/0",
    );
    assert_no_ref(&r15, &r15_build.id, "calls", "size/1");
    assert_no_ref(&r15, &r15_build.id, "calls", "unit/1");

    let r15_go = find_sym(&r15, SymbolKind::Function, "MyApp::Round15KernelOnly::go/1");
    assert_has_ref(&r15, &r15_go.id, "calls", "MyApp::Helpers::length/1");
    assert_no_ref(&r15, &r15_go.id, "calls", "MyApp::Helpers::case/2");

    let r15_req_eu = find_sym(&r15, SymbolKind::Module, "MyApp::Round15RequireExUnit");
    assert!(r15_req_eu.is_test);
    let r15_req_helper = find_sym(
        &r15,
        SymbolKind::Function,
        "MyApp::Round15RequireExUnit::helper/0",
    );
    assert!(r15_req_helper.is_test);

    // Round 16: arity-aware Kernel builtins (`send/1` vs `send/2`), `defdelegate` after a
    // bodyless header, parenthesized keyword module bodies, and `Kernel.match?/2` pattern arg.
    let r16_src = r#"defmodule MyApp.Round16Mailer do
  import MyApp.Mailer

  def dispatch(pid, msg) do
    send(msg)
    send(pid, msg)
  end
end

defmodule MyApp.Round16Delegate do
  def fetch(id, opts \\ [])
  defdelegate fetch(id, opts), to: MyApp.Store
end

defmodule MyApp.Round16ParenMod, do: (alias MyApp.Dep; def foo(), do: Dep.bar())

defmodule MyApp.Round16Match do
  defp value, do: :v

  def check(result) do
    _ok = match?({:ok, value} when is_integer(value), result)
    _st = match?(%MyApp.Inner{name: value}, result)
    :ok
  end

  def check_no_leak(result) do
    _ok = match?({:ok, value}, result)
    value
  end
end
"#;
    let r16 = must_ok(
        ext.extract_elixir_file("lib/round16.ex", r16_src),
        "extract round16",
    );

    let r16_dispatch = find_sym(
        &r16,
        SymbolKind::Function,
        "MyApp::Round16Mailer::dispatch/2",
    );
    assert_has_ref(&r16, &r16_dispatch.id, "calls", "MyApp::Mailer::send/1");
    assert_no_ref(&r16, &r16_dispatch.id, "calls", "MyApp::Mailer::send/2");

    let r16_fetch = find_sym(
        &r16,
        SymbolKind::Function,
        "MyApp::Round16Delegate::fetch/2",
    );
    let (mk, mv) = encode_elixir_min_arity_entry(&r16_fetch.id, 1);
    assert_eq!(
        r16.import_aliases.get(&mk).map(String::as_str),
        Some(mv.as_str())
    );
    assert_has_ref(&r16, &r16_fetch.id, "calls", "MyApp::Store::fetch/2");

    let r16_paren_foo = find_sym(&r16, SymbolKind::Function, "MyApp::Round16ParenMod::foo/0");
    assert_has_ref(&r16, &r16_paren_foo.id, "calls", "MyApp::Dep::bar/0");

    let r16_check = find_sym(&r16, SymbolKind::Function, "MyApp::Round16Match::check/1");
    assert_no_ref(&r16, &r16_check.id, "calls", "MyApp::Round16Match::value/0");
    assert_has_ref(&r16, &r16_check.id, "references", "MyApp::Inner");

    let r16_no_leak = find_sym(
        &r16,
        SymbolKind::Function,
        "MyApp::Round16Match::check_no_leak/1",
    );
    assert_has_ref(
        &r16,
        &r16_no_leak.id,
        "calls",
        "MyApp::Round16Match::value/0",
    );

    // Round 17: private visibility markers (`defp`/`defmacrop`/`defguardp`), same-module
    // local call hint, and `Kernel.get_in/1` (Elixir 1.17+).
    let r17_src = r#"defmodule MyApp.Round17Vis do
  defp priv_fn(x), do: x
  defmacrop priv_mac(x), do: x
  defguardp priv_guard(x) when is_integer(x)
  def pub_fn(x), do: priv_fn(x)
  defmacro pub_mac(x), do: x
  def remote_self(x), do: MyApp.Round17Vis.priv_fn(x)
end

defmodule MyApp.Round17GetIn do
  import MyApp.Helpers

  def read_one(user), do: get_in(user.profile.name)
end

defmodule MyApp.Round17LocalGetIn do
  defp get_in(x), do: x
  def read_one(user), do: get_in(user)
end
"#;
    let r17 = must_ok(
        ext.extract_elixir_file("lib/round17.ex", r17_src),
        "extract round17",
    );

    for qname in [
        "MyApp::Round17Vis::priv_fn/1",
        "MyApp::Round17Vis::priv_mac/1",
        "MyApp::Round17Vis::priv_guard/1",
    ] {
        let sym = find_sym(&r17, SymbolKind::Function, qname);
        let (pk, pv) = encode_elixir_private_entry(&sym.id);
        assert_eq!(
            r17.import_aliases.get(&pk).map(String::as_str),
            Some(pv.as_str()),
            "expected private marker for {qname}"
        );
    }
    for qname in [
        "MyApp::Round17Vis::pub_fn/1",
        "MyApp::Round17Vis::pub_mac/1",
    ] {
        let sym = find_sym(&r17, SymbolKind::Function, qname);
        let (pk, _) = encode_elixir_private_entry(&sym.id);
        assert!(
            !r17.import_aliases.contains_key(&pk),
            "did not expect private marker for public {qname}"
        );
    }

    let r17_pub = find_sym(&r17, SymbolKind::Function, "MyApp::Round17Vis::pub_fn/1");
    assert!(
        r17.relations.iter().any(|r| {
            r.from_id == r17_pub.id
                && r.relation_type == "calls"
                && matches!(
                    &r.target,
                    RelationTarget::SymbolRef(t)
                        if t.name == "MyApp::Round17Vis::priv_fn/1"
                            && t.owner_type.as_deref() == Some(ELIXIR_LOCAL_CALL_HINT)
                )
        }),
        "expected same-module local call hint on priv_fn/1"
    );
    let r17_remote_self = find_sym(
        &r17,
        SymbolKind::Function,
        "MyApp::Round17Vis::remote_self/1",
    );
    assert!(
        r17.relations.iter().any(|r| {
            r.from_id == r17_remote_self.id
                && r.relation_type == "calls"
                && matches!(
                    &r.target,
                    RelationTarget::SymbolRef(t)
                        if t.name == "MyApp::Round17Vis::priv_fn/1" && t.owner_type.is_none()
                )
        }),
        "expected remote self-call NOT to carry ELIXIR_LOCAL_CALL_HINT"
    );

    let r17_get_in = find_sym(
        &r17,
        SymbolKind::Function,
        "MyApp::Round17GetIn::read_one/1",
    );
    assert_no_ref(&r17, &r17_get_in.id, "calls", "MyApp::Helpers::get_in/1");
    assert_no_ref(&r17, &r17_get_in.id, "calls", "get_in/1");

    let r17_local_get_in = find_sym(
        &r17,
        SymbolKind::Function,
        "MyApp::Round17LocalGetIn::read_one/1",
    );
    assert_has_ref(
        &r17,
        &r17_local_get_in.id,
        "calls",
        "MyApp::Round17LocalGetIn::get_in/1",
    );

    // Round 18: ExUnit DSL gated on test context, qualified `Kernel.match?/2` patterns,
    // `assert_receive`/`assert_received`/`refute_receive` patterns, and stubless ref hints.
    let r18_src = r#"defmodule MyApp.Round18ProdDsl do
  import MyApp.Dsl
  test(MyApp.Config.load())
  setup(MyApp.Config.init())
end

defmodule MyApp.Round18QualMatch do
  defp value, do: :v

  def check(result) do
    _a = Kernel.match?({:ok, value} when is_integer(value), result)
    _b = Elixir.Kernel.match?(%MyApp.Inner{name: value}, result)
    value
  end
end

defmodule MyApp.Round18Hints do
  @behaviour MyApp.SomeBeh
  def cap, do: &MyApp.Client.fetch/1
  def st, do: %MyApp.User{}
end

defmodule MyApp.Round18RecvTest do
  use ExUnit.Case

  defp value, do: :v
  defp item, do: :i
  defp timeout_ms, do: 50
  defp use_item(x), do: x

  test "assert receive binds pattern vars" do
    assert_receive {:ok, value}, timeout_ms()
    assert value == 1
  end

  test "assert received binds pattern vars" do
    assert_received {:item, item}
    use_item(item)
  end

  test "refute receive does not leak pattern vars" do
    refute_receive {:err, value}
    value
  end
end
"#;
    let r18 = must_ok(
        ext.extract_elixir_file("lib/round18.ex", r18_src),
        "extract round18",
    );

    let r18_prod = find_sym(&r18, SymbolKind::Module, "MyApp::Round18ProdDsl");
    assert!(!r18_prod.is_test);
    assert_eq!(
        r18.symbols
            .iter()
            .filter(|s| s.name.starts_with("test:") && s.qualified_name.contains("Round18ProdDsl"))
            .count(),
        0
    );
    assert_has_ref(&r18, &r18_prod.id, "calls", "MyApp::Dsl::test/1");
    assert_has_ref(&r18, &r18_prod.id, "calls", "MyApp::Config::load/0");
    assert_has_ref(&r18, &r18_prod.id, "calls", "MyApp::Dsl::setup/1");
    assert_has_ref(&r18, &r18_prod.id, "calls", "MyApp::Config::init/0");

    let r18_qmatch = find_sym(
        &r18,
        SymbolKind::Function,
        "MyApp::Round18QualMatch::check/1",
    );
    assert_has_ref(&r18, &r18_qmatch.id, "references", "MyApp::Inner");
    // `value` after both Kernel.match? calls still binds local `value/0` (count == 1, not 3).
    assert_eq!(
        sym_ref_targets(&r18, &r18_qmatch.id, "calls")
            .into_iter()
            .filter(|t| *t == "MyApp::Round18QualMatch::value/0")
            .count(),
        1
    );

    let r18_recv_1 = find_sym(
        &r18,
        SymbolKind::Function,
        "MyApp::Round18RecvTest::test:assert receive binds pattern vars",
    );
    assert_has_ref(
        &r18,
        &r18_recv_1.id,
        "calls",
        "MyApp::Round18RecvTest::timeout_ms/0",
    );
    assert_no_ref(
        &r18,
        &r18_recv_1.id,
        "calls",
        "MyApp::Round18RecvTest::value/0",
    );

    let r18_recv_2 = find_sym(
        &r18,
        SymbolKind::Function,
        "MyApp::Round18RecvTest::test:assert received binds pattern vars",
    );
    assert_has_ref(
        &r18,
        &r18_recv_2.id,
        "calls",
        "MyApp::Round18RecvTest::use_item/1",
    );
    assert_no_ref(
        &r18,
        &r18_recv_2.id,
        "calls",
        "MyApp::Round18RecvTest::item/0",
    );

    let r18_refute = find_sym(
        &r18,
        SymbolKind::Function,
        "MyApp::Round18RecvTest::test:refute receive does not leak pattern vars",
    );
    assert_eq!(
        sym_ref_targets(&r18, &r18_refute.id, "calls")
            .into_iter()
            .filter(|t| *t == "MyApp::Round18RecvTest::value/0")
            .count(),
        1
    );

    for expected_hint in ["fn:fetch", "ty:User", "ty:SomeBeh", "ty:Inner"] {
        let (hk, hv) = encode_elixir_ref_hint_entry(expected_hint);
        assert_eq!(
            r18.import_aliases.get(&hk).map(String::as_str),
            Some(hv.as_str()),
            "expected persisted ref hint {expected_hint}"
        );
    }
}

/// Verifies `defprotocol`, `defimpl` (single and list `for:`), `@behaviour`, `@callback`,
/// `@type`/`@typep`/`@opaque`, and user vs reserved module attributes.
pub fn contract_protocols_impls_behaviours_and_attributes<E: ElixirExtractor>(ext: &E) {
    let src = r#"defprotocol MyApp.Serializable do
  def serialize(data)
end

defimpl MyApp.Serializable, for: MyApp.Item do
  def serialize(item), do: helper(item)
  defp helper(item), do: item.name
end

defimpl MyApp.Serializable, for: [Integer, # numeric target
  Float] do
  def serialize(num), do: to_string(num)
end

defmodule MyApp.Worker do
  @moduledoc "worker docs"
  @behaviour MyApp.Storage
  @timeout 5000
  @timeout 10000
  @type id :: integer()
  @typep internal :: map()
  @opaque token :: binary()
  @callback load(id) :: {:ok, term()} | :error
  @macrocallback register(atom()) :: Macro.t()

  @doc "loads an item"
  def load(id), do: id
end
"#;
    let file = must_ok(
        ext.extract_elixir_file("lib/proto.ex", src),
        "extract proto",
    );

    let proto = find_sym(&file, SymbolKind::Interface, "MyApp::Serializable");
    let proto_fn = find_sym(
        &file,
        SymbolKind::Method,
        "MyApp::Serializable::serialize/1",
    );
    assert_eq!(proto_fn.name, "serialize/1");
    assert!(contains_children(&file, &proto.id).contains(&proto_fn.id.as_str()));

    let impl_fn = find_sym(
        &file,
        SymbolKind::Method,
        "MyApp::Item[MyApp.Serializable]::serialize/1",
    );
    assert_has_ref(
        &file,
        &impl_fn.id,
        "implements_method",
        "MyApp::Serializable::serialize/1",
    );
    assert_has_ref(
        &file,
        &impl_fn.id,
        "calls",
        "MyApp::Item[MyApp.Serializable]::helper/1",
    );
    assert_no_ref(&file, &impl_fn.id, "calls", "MyApp::Item::helper/1");
    let file_id = format!("file:{}", file.rel_path);
    assert_has_ref(&file, &file_id, "implements", "MyApp::Serializable");
    assert_has_ref(&file, &file_id, "references", "MyApp::Item");

    let _multi_impl_fn = find_sym(
        &file,
        SymbolKind::Method,
        "Integer,Float[MyApp.Serializable]::serialize/1",
    );
    assert_has_ref(&file, &file_id, "references", "Integer");
    assert_has_ref(&file, &file_id, "references", "Float");

    let worker = find_sym(&file, SymbolKind::Module, "MyApp::Worker");
    assert_has_ref(&file, &worker.id, "implements", "MyApp::Storage");

    assert_eq!(
        count_sym(&file, SymbolKind::Const, "MyApp::Worker::timeout"),
        1
    );
    assert_eq!(
        count_sym(&file, SymbolKind::Const, "MyApp::Worker::moduledoc"),
        0
    );
    assert_eq!(count_sym(&file, SymbolKind::Const, "MyApp::Worker::doc"), 0);

    let _t1 = find_sym(&file, SymbolKind::TypeAlias, "MyApp::Worker::id");
    let _t2 = find_sym(&file, SymbolKind::TypeAlias, "MyApp::Worker::internal");
    let _t3 = find_sym(&file, SymbolKind::TypeAlias, "MyApp::Worker::token");

    let _cb = find_sym(&file, SymbolKind::Method, "MyApp::Worker::load/1");
    let _mcb = find_sym(&file, SymbolKind::Method, "MyApp::Worker::register/1");
}

/// Verifies ExUnit test modules (`use ExUnit.Case`), `describe` groups, `test` blocks,
/// `setup` / `setup_all`, and suppression of assertion macros.
pub fn contract_exunit_tests_and_describe_blocks<E: ElixirExtractor>(ext: &E) {
    let src = r#"defmodule MyApp.ServiceTest do
  use ExUnit.Case, async: true
  alias MyApp.Service

  setup %{user: user} do
    alias MyApp.SetupOnly, as: S
    S.init()
    Service.reset()
    user
  end

  defp user, do: :u

  test "runs standalone" do
    S.init()
    assert Service.ping() == :pong
  end

  describe "create/1" do
    alias MyApp.DescribeOnly, as: D

    test "inserts record", %{user: user} do
      D.check()
      res = Service.create(user)
      assert res == :ok
    end
  end

  describe "other" do
    test "does not inherit describe alias" do
      D.check()
    end
  end
end
"#;
    let file = must_ok(
        ext.extract_elixir_file("test/my_app/service_test.exs", src),
        "extract exunit",
    );

    let test_mod = find_sym(&file, SymbolKind::Module, "MyApp::ServiceTest");
    assert!(test_mod.is_test);
    assert_has_ref(&file, &test_mod.id, "imports", "ExUnit::Case");
    assert_has_ref(&file, &test_mod.id, "calls", "MyApp::SetupOnly::init/0");
    assert_has_ref(&file, &test_mod.id, "calls", "MyApp::Service::reset/0");
    assert_no_ref(&file, &test_mod.id, "calls", "MyApp::ServiceTest::user/0");

    let standalone = find_sym(
        &file,
        SymbolKind::Function,
        "MyApp::ServiceTest::test:runs standalone",
    );
    assert!(standalone.is_test);
    assert_eq!(standalone.name, "test:runs standalone");
    assert_has_ref(&file, &standalone.id, "calls", "S::init/0");
    assert_no_ref(&file, &standalone.id, "calls", "MyApp::SetupOnly::init/0");
    assert_has_ref(&file, &standalone.id, "calls", "MyApp::Service::ping/0");
    assert_no_ref(&file, &standalone.id, "calls", "assert/1");

    let described = find_sym(
        &file,
        SymbolKind::Function,
        "MyApp::ServiceTest::test:create/1: inserts record",
    );
    assert!(described.is_test);
    assert_eq!(described.name, "test:create/1: inserts record");
    assert_has_ref(
        &file,
        &described.id,
        "calls",
        "MyApp::DescribeOnly::check/0",
    );
    assert_has_ref(&file, &described.id, "calls", "MyApp::Service::create/1");
    assert_no_ref(&file, &described.id, "calls", "assert/1");

    let other_desc = find_sym(
        &file,
        SymbolKind::Function,
        "MyApp::ServiceTest::test:other: does not inherit describe alias",
    );
    assert_has_ref(&file, &other_desc.id, "calls", "D::check/0");
    assert_no_ref(
        &file,
        &other_desc.id,
        "calls",
        "MyApp::DescribeOnly::check/0",
    );
}

/// Verifies repeated extractions are deterministic and adversarial inputs never panic.
pub fn contract_determinism_and_no_panic<E: ElixirExtractor>(ext: &E) {
    let src = r#"defmodule MyApp.Det do
  alias MyApp.Dep
  def run(x), do: x |> Dep.step(1)
  def run(x, y), do: Dep.step(x, y)
end
"#;
    let first = must_ok(ext.extract_elixir_file("lib/det.ex", src), "first run");
    let second = must_ok(ext.extract_elixir_file("lib/det.ex", src), "second run");
    assert_eq!(first, second);

    for bad in [
        "",
        "\u{feff}defmodule A do\r\nend\r\n",
        "defmodule",
        "def (((",
        "alias A.{",
        "defimpl P, for: [",
        "@callback",
        "|> |> |>",
        "&Foo.bar/",
        "\"unterminated",
    ] {
        let _ = ext.extract_elixir_file("lib/adv.ex", bad);
    }
}
