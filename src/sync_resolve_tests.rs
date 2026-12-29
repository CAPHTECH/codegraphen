//! Unit tests for `sync_resolve`.

#[cfg(test)]
mod tests {
    use crate::model::SymbolRefTarget;
    use crate::sync_qualified::is_external_stdlib_path_for_family;
    use crate::sync_resolve::*;
    use higher_graphen_core::Id;
    use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

    fn mk_entry(qname: &str) -> SymbolEntry {
        SymbolEntry {
            id: Id::new(format!("sym:a.rs:method:{qname}")).expect("valid id"),
            rel_path: "src/a.rs".to_owned(),
            crate_root: String::new(),
            cell_type: "code.method".to_owned(),
            qualified_name: qname.to_owned(),
            is_test: false,
            language_family: "rust",
        }
    }

    #[test]
    fn matches_type_method_covers_exact_and_trait_impls() {
        assert!(mk_entry("Store::new").matches_type_method("Store", "new"));
        assert!(mk_entry("m::Store::new").matches_type_method("Store", "new"));
        assert!(mk_entry("Store[Trait]::run").matches_type_method("Store", "run"));
        assert!(mk_entry("m::Store[std::fmt::Display]::fmt").matches_type_method("Store", "fmt"));
        assert!(!mk_entry("MyStore::new").matches_type_method("Store", "new"));
        assert!(!mk_entry("Store[A[B]]::run").matches_type_method("Store", "run"));
        assert!(!mk_entry("Store::other").matches_type_method("Store", "new"));
    }

    #[test]
    fn elixir_multi_segment_disambiguation_and_default_arg_fallback() {
        let mut index = SymbolIndex {
            entries: Vec::new(),
            by_short_name: HashMap::new(),
            by_qualified: HashMap::new(),
            by_type_method: HashMap::new(),
            elixir_by_base_name: HashMap::new(),
            elixir_min_arities: HashMap::new(),
            elixir_macros: HashSet::new(),
            elixir_privates: HashSet::new(),
            workspace_crates: BTreeMap::new(),
            non_empty_crate_roots: Vec::new(),
            manifest_dirs: BTreeSet::new(),
            reachable_prod_crates: BTreeMap::new(),
            reachable_test_crates: BTreeMap::new(),
            path_mod_targets: HashMap::new(),
            crate_path_mod_targets: HashMap::new(),
        };
        let insert_ex = |idx: &mut SymbolIndex, rel: &str, kind: &str, qname: &str| {
            let id = Id::new(format!("sym:{rel}:{kind}:{qname}")).expect("id");
            idx.insert(SymbolEntry {
                id: id.clone(),
                rel_path: rel.to_owned(),
                crate_root: String::new(),
                cell_type: format!("code.{kind}"),
                qualified_name: qname.to_owned(),
                is_test: false,
                language_family: "elixir",
            });
            id
        };

        let acc_create = insert_ex(
            &mut index,
            "lib/my_app/accounts/user.ex",
            "function",
            "MyApp::Accounts::User::create/1",
        );
        let _bill_create = insert_ex(
            &mut index,
            "lib/my_app/billing/user.ex",
            "function",
            "MyApp::Billing::User::create/1",
        );
        let client_fetch_2 = insert_ex(
            &mut index,
            "lib/my_app/client.ex",
            "function",
            "MyApp::Client::fetch/2",
        );
        index
            .elixir_min_arities
            .insert(client_fetch_2.as_str().to_owned(), 1);
        let _client_strict_2 = insert_ex(
            &mut index,
            "lib/my_app/client.ex",
            "function",
            "MyApp::Client::strict/2",
        );
        let exact_1 = insert_ex(
            &mut index,
            "lib/my_app/exact.ex",
            "function",
            "MyApp::Exact::fetch/1",
        );
        let _exact_2 = insert_ex(
            &mut index,
            "lib/my_app/exact.ex",
            "function",
            "MyApp::Exact::fetch/2",
        );
        let rust_kernel_new = Id::new("sym:src/kernel.rs:method:Kernel::new").expect("id");
        index.insert(SymbolEntry {
            id: rust_kernel_new.clone(),
            rel_path: "src/kernel.rs".to_owned(),
            crate_root: String::new(),
            cell_type: "code.method".to_owned(),
            qualified_name: "Kernel::new".to_owned(),
            is_test: false,
            language_family: "rust",
        });

        let no_aliases = BTreeMap::new();
        // Multi-segment disambiguation resolves strictly to Accounts::User::create/1.
        match index.resolve(
            "calls",
            "lib/my_app/service.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("MyApp::Accounts::User::create/1"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, acc_create),
            _ => panic!("expected unique MyApp::Accounts::User::create/1"),
        }
        // Suffix-only module names MUST NOT match full Elixir owner paths.
        for wrong in [
            "Accounts::User::create/1",
            "User::create/1",
            "OtherApp::User::create/1",
            "Client::fetch/1",
        ] {
            assert!(
                matches!(
                    index.resolve(
                        "calls",
                        "lib/my_app/service.ex",
                        "elixir",
                        false,
                        &SymbolRefTarget::plain(wrong),
                        &no_aliases,
                    ),
                    ResolveOutcome::Unresolved
                ),
                "suffix/unindexed module name {wrong} must not resolve"
            );
        }
        // Default-arg fallback binds fetch/1 -> fetch/2 when min_arity=1 is declared.
        match index.resolve(
            "calls",
            "lib/my_app/service.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("MyApp::Client::fetch/1"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, client_fetch_2),
            _ => panic!("expected default-arg fallback to MyApp::Client::fetch/2"),
        }
        // Higher-arity definition WITHOUT declared default args must NOT match fewer args.
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/service.ex",
                "elixir",
                false,
                &SymbolRefTarget::plain("MyApp::Client::strict/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/service.ex",
                "elixir",
                false,
                &SymbolRefTarget::plain("strict/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));
        // Exact arity match takes priority over higher-arity definition.
        match index.resolve(
            "calls",
            "lib/my_app/service.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("MyApp::Exact::fetch/1"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, exact_1),
            _ => panic!("expected exact match MyApp::Exact::fetch/1"),
        }
        // Rust user-defined `Kernel::new` is NOT suppressed, while Elixir `Kernel::is_nil/1` is.
        match index.resolve(
            "calls",
            "src/main.rs",
            "rust",
            false,
            &SymbolRefTarget::plain("Kernel::new"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, rust_kernel_new),
            _ => panic!("expected Rust Kernel::new to resolve cleanly"),
        }
        assert!(is_external_stdlib_path_for_family(
            "Kernel::is_nil/1",
            "elixir"
        ));
        assert!(!is_external_stdlib_path_for_family("Kernel::new", "rust"));

        // Behaviour module declaring both `@callback run/1` (code.method) and `def run/1`
        // (code.function) resolves calls to the executable function instead of becoming ambiguous;
        // callback-only declarations on a `code.module` stay unresolved while `defprotocol`
        // (`code.interface`) dispatch methods remain reachable.
        let _beh_mod = insert_ex(&mut index, "lib/my_app/beh.ex", "module", "MyApp::Beh");
        let beh_fn = insert_ex(
            &mut index,
            "lib/my_app/beh.ex",
            "function",
            "MyApp::Beh::run/1",
        );
        let _beh_cb = insert_ex(
            &mut index,
            "lib/my_app/beh.ex",
            "method",
            "MyApp::Beh::run/1",
        );
        let _cb_only_mod = insert_ex(
            &mut index,
            "lib/my_app/callback_only.ex",
            "module",
            "MyApp::CallbackOnly",
        );
        let _cb_only = insert_ex(
            &mut index,
            "lib/my_app/callback_only.ex",
            "method",
            "MyApp::CallbackOnly::missing/1",
        );
        let _proto_iface = insert_ex(
            &mut index,
            "lib/my_app/proto.ex",
            "interface",
            "MyApp::Proto",
        );
        let proto_method = insert_ex(
            &mut index,
            "lib/my_app/proto.ex",
            "method",
            "MyApp::Proto::serialize/1",
        );
        match index.resolve(
            "calls",
            "lib/my_app/service.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("MyApp::Beh::run/1"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, beh_fn),
            _ => panic!("expected executable MyApp::Beh::run/1 over @callback"),
        }
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/service.ex",
                "elixir",
                false,
                &SymbolRefTarget::plain("MyApp::CallbackOnly::missing/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));
        match index.resolve(
            "calls",
            "lib/my_app/service.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("MyApp::Proto::serialize/1"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, proto_method),
            _ => panic!("expected protocol dispatch MyApp::Proto::serialize/1"),
        }

        // Elixir `@behaviour` (`implements`) requires exact qualified module match.
        let storage_mod = insert_ex(
            &mut index,
            "lib/my_app/storage.ex",
            "module",
            "MyApp::Storage",
        );
        assert!(matches!(
            index.resolve(
                "implements",
                "lib/my_app/service.ex",
                "elixir",
                false,
                &SymbolRefTarget::plain("Storage"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));
        match index.resolve(
            "implements",
            "lib/my_app/service.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("MyApp::Storage"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, storage_mod),
            _ => panic!("expected exact MyApp::Storage behaviour match"),
        }

        // Elixir `imports` requires exact qualified match (no suffix fallback), and bare
        // unimported calls must not bind to another module's default-arg function.
        let other_acc_user = insert_ex(
            &mut index,
            "lib/other/accounts/user.ex",
            "struct",
            "Other::Accounts::User",
        );
        assert!(matches!(
            index.resolve(
                "imports",
                "lib/my_app/service.ex",
                "elixir",
                false,
                &SymbolRefTarget::plain("Accounts::User"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));
        match index.resolve(
            "imports",
            "lib/my_app/service.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("Other::Accounts::User"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, other_acc_user),
            _ => panic!("expected exact Other::Accounts::User import match"),
        }
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/service.ex",
                "elixir",
                false,
                &SymbolRefTarget::plain("fetch/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));

        // Elixir `implements_method` requires exact qualified protocol match (no suffix fallback).
        assert!(matches!(
            index.resolve(
                "implements_method",
                "lib/my_app/impl.ex",
                "elixir",
                false,
                &SymbolRefTarget::plain("Proto::serialize/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));
        match index.resolve(
            "implements_method",
            "lib/my_app/impl.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("MyApp::Proto::serialize/1"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, proto_method),
            _ => panic!("expected exact MyApp::Proto::serialize/1 implements_method match"),
        }

        // Callable-kind hints (`only: :functions` / `only: :macros`) filter both exact
        // and default-argument Elixir matches.
        let mac_exact = insert_ex(
            &mut index,
            "lib/my_app/macros.ex",
            "function",
            "MyApp::Macros::dbg_mac/1",
        );
        index.elixir_macros.insert(mac_exact.as_str().to_owned());
        let mac_def = insert_ex(
            &mut index,
            "lib/my_app/macros.ex",
            "function",
            "MyApp::Macros::opt_mac/2",
        );
        index.elixir_macros.insert(mac_def.as_str().to_owned());
        index
            .elixir_min_arities
            .insert(mac_def.as_str().to_owned(), 1);

        let fn_only = |name: &str| SymbolRefTarget {
            name: name.to_owned(),
            is_self_call: false,
            is_method_call: false,
            receiver_type_hint: None,
            owner_type: Some(crate::analyzer::elixir_spec::ELIXIR_ONLY_FUNCTIONS_HINT.to_owned()),
        };
        let mac_only = |name: &str| SymbolRefTarget {
            name: name.to_owned(),
            is_self_call: false,
            is_method_call: false,
            receiver_type_hint: None,
            owner_type: Some(crate::analyzer::elixir_spec::ELIXIR_ONLY_MACROS_HINT.to_owned()),
        };

        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/caller.ex",
                "elixir",
                false,
                &fn_only("MyApp::Accounts::User::create/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unique(id) if id == acc_create
        ));
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/caller.ex",
                "elixir",
                false,
                &fn_only("MyApp::Client::fetch/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unique(id) if id == client_fetch_2
        ));
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/caller.ex",
                "elixir",
                false,
                &fn_only("MyApp::Macros::dbg_mac/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/caller.ex",
                "elixir",
                false,
                &fn_only("MyApp::Macros::opt_mac/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/caller.ex",
                "elixir",
                false,
                &mac_only("MyApp::Macros::dbg_mac/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unique(id) if id == mac_exact
        ));
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/caller.ex",
                "elixir",
                false,
                &mac_only("MyApp::Macros::opt_mac/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unique(id) if id == mac_def
        ));
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/caller.ex",
                "elixir",
                false,
                &mac_only("MyApp::Accounts::User::create/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/caller.ex",
                "elixir",
                false,
                &mac_only("MyApp::Client::fetch/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));

        // Elixir qualified paths must resolve independently of Rust Cargo workspace crate names.
        index
            .workspace_crates
            .insert("MyApp".to_owned(), vec!["crates/my_app".to_owned()]);
        match index.resolve(
            "calls",
            "lib/my_app/service.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("MyApp::Accounts::User::create/1"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, acc_create),
            _ => panic!("expected MyApp::Accounts::User::create/1 despite matching Rust crate"),
        }
        match index.resolve(
            "calls",
            "lib/my_app/service.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("MyApp::Client::fetch/1"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, client_fetch_2),
            _ => panic!("expected MyApp::Client::fetch/1 default fallback despite Rust crate"),
        }

        // Private definitions (`defp`/`defmacrop`/`defguardp`) bind ONLY to same-file local calls.
        let priv_fn = insert_ex(
            &mut index,
            "lib/my_app/secret.ex",
            "function",
            "MyApp::Secret::hidden/1",
        );
        index.elixir_privates.insert(priv_fn.as_str().to_owned());
        let local_hint = |name: &str| SymbolRefTarget {
            name: name.to_owned(),
            is_self_call: false,
            is_method_call: false,
            receiver_type_hint: None,
            owner_type: Some(crate::analyzer::elixir_spec::ELIXIR_LOCAL_CALL_HINT.to_owned()),
        };
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/secret.ex",
                "elixir",
                false,
                &local_hint("MyApp::Secret::hidden/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unique(id) if id == priv_fn
        ));
        for target in [
            SymbolRefTarget::plain("MyApp::Secret::hidden/1"),
            fn_only("MyApp::Secret::hidden/1"),
            mac_only("MyApp::Secret::hidden/1"),
            local_hint("MyApp::Secret::hidden/1"),
        ] {
            let caller = if target.owner_type.as_deref()
                == Some(crate::analyzer::elixir_spec::ELIXIR_LOCAL_CALL_HINT)
            {
                "lib/my_app/other.ex"
            } else {
                "lib/my_app/secret.ex"
            };
            assert!(
                matches!(
                    index.resolve("calls", caller, "elixir", false, &target, &no_aliases),
                    ResolveOutcome::Unresolved
                ),
                "private Elixir def must not resolve for caller={caller} target={target:?}"
            );
        }
    }
}
