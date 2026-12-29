//! Lexical alias/import/require/use and multi-module isolation conformance checks.

use super::elixir_conformance::{
    assert_has_ref, assert_no_ref, find_sym, must_ok, sym_ref_targets,
};
use super::elixir_spec::{
    encode_elixir_min_arity_entry, encode_elixir_private_entry, encode_elixir_ref_hint_entry,
    ElixirExtractor, ELIXIR_LOCAL_CALL_HINT,
};
use crate::model::{RelationTarget, SymbolKind};

pub(super) fn run<E: ElixirExtractor>(ext: &E) {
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
