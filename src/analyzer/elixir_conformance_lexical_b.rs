//! Lexical alias/import/require/use and multi-module isolation conformance checks.

use super::elixir_conformance::{assert_has_ref, assert_no_ref, find_sym, must_ok};
use super::elixir_spec::{
    encode_elixir_macro_entry, ElixirExtractor, ELIXIR_ONLY_FUNCTIONS_HINT, ELIXIR_ONLY_MACROS_HINT,
};
use crate::model::{RelationTarget, SymbolKind};

pub(super) fn run<E: ElixirExtractor>(ext: &E) {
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
}
