//! Lexical alias/import/require/use and multi-module isolation conformance checks.

use super::elixir_conformance::{assert_has_ref, assert_no_ref, count_sym, find_sym, must_ok};
use super::elixir_spec::ElixirExtractor;
use crate::model::SymbolKind;

pub(super) fn run<E: ElixirExtractor>(ext: &E) {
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
}
