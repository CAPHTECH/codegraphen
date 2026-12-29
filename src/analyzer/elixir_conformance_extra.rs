//! Protocol/behaviour, ExUnit, and determinism conformance checks for Elixir.

use super::elixir_conformance::{
    assert_has_ref, assert_no_ref, contains_children, count_sym, find_sym, must_ok,
};
use super::elixir_spec::ElixirExtractor;
use crate::model::SymbolKind;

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
