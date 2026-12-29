//! Persistent BoDD conformance test runner for the Elixir analyzer
//! (`elixir_spec` <-> `elixir`).
//!
//! Uses explicit `#[test]` functions (no `macro_rules!`) so every test-to-contract
//! call edge stays visible to static analysis in `codegraphen`.

use codegraphen::analyzer::elixir::ElixirAnalyzer;
use codegraphen::analyzer::elixir_conformance;
use codegraphen::analyzer::elixir_spec::ElixirExtractor;
use proptest::prelude::*;

#[test]
fn spec_helpers() {
    elixir_conformance::contract_spec_helpers();
}

#[test]
fn empty_and_syntax_error_fail_closed() {
    elixir_conformance::contract_empty_and_syntax_error_fail_closed(&ElixirAnalyzer::new());
}

#[test]
fn modules_nesting_and_structs() {
    elixir_conformance::contract_modules_nesting_and_structs(&ElixirAnalyzer::new());
}

#[test]
fn arity_separation_and_multi_clause_merging() {
    elixir_conformance::contract_arity_separation_and_multi_clause_merging(&ElixirAnalyzer::new());
}

#[test]
fn default_args_guards_and_bodyless_head() {
    elixir_conformance::contract_default_args_guards_and_bodyless_head(&ElixirAnalyzer::new());
}

#[test]
fn macros_guards_and_defdelegate() {
    elixir_conformance::contract_macros_guards_and_defdelegate(&ElixirAnalyzer::new());
}

#[test]
fn pipes_captures_and_module_self_calls() {
    elixir_conformance::contract_pipes_captures_and_module_self_calls(&ElixirAnalyzer::new());
}

#[test]
fn lexical_aliases_imports_and_multi_module_isolation() {
    elixir_conformance::contract_lexical_aliases_imports_and_multi_module_isolation(
        &ElixirAnalyzer::new(),
    );
}

#[test]
fn protocols_impls_behaviours_and_attributes() {
    elixir_conformance::contract_protocols_impls_behaviours_and_attributes(&ElixirAnalyzer::new());
}

#[test]
fn exunit_tests_and_describe_blocks() {
    elixir_conformance::contract_exunit_tests_and_describe_blocks(&ElixirAnalyzer::new());
}

#[test]
fn determinism_and_no_panic() {
    elixir_conformance::contract_determinism_and_no_panic(&ElixirAnalyzer::new());
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 32,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_elixir_never_panics_and_is_deterministic(source in ".*") {
        let analyzer = ElixirAnalyzer::new();
        let first = analyzer.extract_elixir_file("lib/fuzz.ex", &source);
        let second = analyzer.extract_elixir_file("lib/fuzz.ex", &source);
        if let (Ok(a), Ok(b)) = (first, second) {
            prop_assert_eq!(a, b);
        }
    }
}
