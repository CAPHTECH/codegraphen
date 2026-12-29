//! Relation resolution entry point, stdlib/prelude stub suppression,
//! generic method filtering, and unresolved placeholder cell helpers.

use crate::error::Result;
use crate::model::{ExtractedFile, ExtractedRelation, RelationTarget, SymbolRefTarget};
use crate::storage::is_test_rel_path;
use crate::sync::{
    code_provenance, code_provenance_uri_only, compact_inc_id, UNRESOLVED_SOURCE_URI,
};
use crate::sync_qualified::{expand_leading_module_alias, is_external_stdlib_path_for_family};
use crate::sync_resolve::{ResolveOutcome, SymbolIndex};
use higher_graphen_core::{Confidence, Id, Provenance, SourceKind, SourceRef};
use higher_graphen_structure::space::{Cell, Incidence, IncidenceOrientation};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn language_family_for_id(lang: &str) -> &'static str {
    language_family(lang)
}

pub(crate) fn language_family(lang: &str) -> &'static str {
    match lang {
        "typescript" | "tsx" | "javascript" => "js_ts",
        "rust" => "rust",
        "python" => "python",
        "go" => "go",
        "kotlin" => "kotlin",
        "swift" => "swift",
        "php" => "php",
        "java" => "java",
        "c" | "cpp" => "c_cpp",
        "csharp" => "csharp",
        "elixir" => "elixir",
        "markdown" | "spec" => "spec",
        _ => "other",
    }
}

pub(crate) fn is_generic_method_name(name: &str) -> bool {
    let name = crate::analyzer::elixir_spec::split_elixir_arity_name(name).map_or(name, |(b, _)| b);
    matches!(
        name,
        "new"
            | "default"
            | "clone"
            | "fmt"
            | "from"
            | "into"
            | "try_from"
            | "try_into"
            | "eq"
            | "cmp"
            | "partial_cmp"
            | "hash"
            | "deref"
            | "drop"
            | "as_ref"
            | "as_mut"
            | "as_str"
            | "as_slice"
            | "as_bytes"
            | "as_deref"
            | "to_string"
            | "len"
            | "is_empty"
            | "iter"
            | "into_iter"
            | "next"
            | "push"
            | "push_str"
            | "pop"
            | "insert"
            | "remove"
            | "get"
            | "get_mut"
            | "set"
            | "clear"
            | "retain"
            | "drain"
            | "sort"
            | "sort_by"
            | "sort_by_key"
            | "sort_unstable"
            | "dedup"
            | "truncate"
            | "reverse"
            | "first"
            | "last"
            | "min"
            | "max"
            | "clamp"
            | "count"
            | "sum"
            | "zip"
            | "chain"
            | "enumerate"
            | "take"
            | "skip"
            | "take_while"
            | "skip_while"
            | "step_by"
            | "cycle"
            | "rev"
            | "windows"
            | "chunks"
            | "chunks_exact"
            | "swap"
            | "binary_search"
            | "position"
            | "rposition"
            | "partition"
            | "flatten"
            | "transpose"
            | "extend"
            | "collect"
            | "with_capacity"
            | "reserve"
            | "shrink_to_fit"
            | "capacity"
            | "keys"
            | "values"
            | "into_keys"
            | "into_values"
            | "entry"
            | "or_insert"
            | "or_insert_with"
            | "or_default"
            | "contains_key"
            | "unwrap"
            | "unwrap_or"
            | "unwrap_or_else"
            | "unwrap_or_default"
            | "expect"
            | "ok"
            | "ok_or"
            | "ok_or_else"
            | "err"
            | "is_some"
            | "is_some_and"
            | "is_none"
            | "is_none_or"
            | "is_ok"
            | "is_err"
            | "map"
            | "map_or"
            | "map_or_else"
            | "map_err"
            | "flat_map"
            | "filter_map"
            | "for_each"
            | "inspect"
            | "peek"
            | "copied"
            | "cloned"
            | "and_then"
            | "or_else"
            | "filter"
            | "any"
            | "all"
            | "find"
            | "fold"
            | "contains"
            | "starts_with"
            | "ends_with"
            | "strip_prefix"
            | "strip_suffix"
            | "trim"
            | "trim_start"
            | "trim_end"
            | "trim_matches"
            | "trim_start_matches"
            | "trim_end_matches"
            | "split"
            | "rsplit"
            | "split_once"
            | "rsplit_once"
            | "split_whitespace"
            | "split_ascii_whitespace"
            | "split_at"
            | "join"
            | "replace"
            | "to_owned"
            | "to_vec"
            | "to_lowercase"
            | "to_uppercase"
            | "to_ascii_lowercase"
            | "to_ascii_uppercase"
            | "write"
            | "write_all"
            | "write_str"
            | "write_fmt"
            | "read"
            | "read_to_string"
            | "read_to_end"
            | "read_line"
            | "seek"
            | "sync_all"
            | "flush"
            | "close"
            | "open"
            | "parse"
            | "chars"
            | "bytes"
            | "lines"
            | "display"
            | "exists"
            | "is_file"
            | "is_dir"
            | "parent"
            | "file_name"
            | "file_stem"
            | "extension"
            | "with_extension"
            | "ancestors"
            | "components"
            | "to_path_buf"
            | "to_str"
            | "to_string_lossy"
            | "metadata"
            | "canonicalize"
            | "saturating_add"
            | "saturating_sub"
            | "checked_add"
            | "checked_sub"
            | "wrapping_add"
            | "abs"
            | "pow"
            | "sqrt"
            | "floor"
            | "ceil"
            | "round"
            | "into_inner"
            | "lock"
            | "try_lock"
            | "borrow"
            | "borrow_mut"
            | "downgrade"
            | "upgrade"
            | "strong_count"
            | "send"
            | "recv"
            | "try_recv"
            | "spawn"
            | "args"
            | "arg"
            | "env"
            | "envs"
            | "current_dir"
            | "output"
            | "status"
            | "stdin"
            | "stdout"
            | "stderr"
    )
}

pub(crate) fn resolve_relation(
    space_id: &Id,
    extracted: &ExtractedFile,
    rel: &ExtractedRelation,
    index: &SymbolIndex,
    accepted_pairs: &BTreeSet<(String, String, String)>,
    needed_stubs: &mut BTreeMap<Id, Cell>,
) -> Result<Vec<Incidence>> {
    let from_id = Id::new(rel.from_id.clone())?;
    let caller_fam = language_family(&extracted.language);
    let is_soft = matches!(
        rel.relation_type.as_str(),
        "references" | "corresponds_to" | "implements_method"
    );

    match &rel.target {
        RelationTarget::LocalCell(cell_id) => {
            let to_id = Id::new(cell_id.clone())?;
            let inc_id = compact_inc_id(&format!(
                "inc:{}:{}:{}->{}",
                extracted.rel_path, rel.relation_type, rel.from_id, cell_id
            ))?;
            let prov = if rel.relation_type == "contains" {
                code_provenance_uri_only(&extracted.rel_path)?
            } else {
                code_provenance(&extracted.rel_path, cell_id)?
            };
            Ok(vec![Incidence::new(
                inc_id,
                space_id.clone(),
                from_id,
                to_id,
                rel.relation_type.clone(),
                IncidenceOrientation::Directed,
            )
            .with_provenance(prov)])
        }
        RelationTarget::SymbolRef(target) => {
            let local_hint = hint_key(target);
            let caller_is_test = extracted
                .symbols
                .iter()
                .find(|s| s.id == rel.from_id)
                .map(|s| s.is_test)
                .unwrap_or_else(|| is_test_rel_path(&extracted.rel_path));
            match index.resolve(
                &rel.relation_type,
                &extracted.rel_path,
                caller_fam,
                caller_is_test,
                target,
                &extracted.import_aliases,
            ) {
                ResolveOutcome::Unique(resolved) => {
                    let inc_id = compact_inc_id(&format!(
                        "inc:{}:{}:{}->{}",
                        extracted.rel_path, rel.relation_type, rel.from_id, local_hint
                    ))?;
                    let prov = code_provenance(&extracted.rel_path, &local_hint)?;
                    Ok(vec![Incidence::new(
                        inc_id,
                        space_id.clone(),
                        from_id,
                        resolved,
                        rel.relation_type.clone(),
                        IncidenceOrientation::Directed,
                    )
                    .with_provenance(prov)])
                }
                ResolveOutcome::Ambiguous(cands) => {
                    let max_fanout = if is_soft { 4 } else { 5 };
                    if rel.relation_type == "calls" && cands.len() <= max_fanout {
                        let conf_val = if cands.len() == 1 {
                            0.50
                        } else {
                            (1.0 / cands.len() as f64).clamp(0.05, 0.85)
                        };
                        let conf = Confidence::new(conf_val)?;
                        let mut out = Vec::with_capacity(cands.len());
                        for cand_id in cands {
                            if accepted_pairs.contains(&(
                                rel.from_id.clone(),
                                cand_id.as_str().to_owned(),
                                "calls".to_owned(),
                            )) {
                                continue;
                            }
                            let inc_id = compact_inc_id(&format!(
                                "inc:{}:possible_calls:{}->{}",
                                extracted.rel_path, rel.from_id, cand_id
                            ))?;
                            let prov = Provenance::new(
                                SourceRef::new(SourceKind::Code)
                                    .with_uri(&extracted.rel_path)?
                                    .with_source_local_id(&local_hint)?,
                                conf,
                            );
                            out.push(
                                Incidence::new(
                                    inc_id,
                                    space_id.clone(),
                                    from_id.clone(),
                                    cand_id,
                                    "possible_calls".to_owned(),
                                    IncidenceOrientation::Directed,
                                )
                                .with_provenance(prov),
                            );
                        }
                        Ok(out)
                    } else if is_soft && cands.len() <= max_fanout {
                        let conf_val = if cands.len() == 1 {
                            0.50
                        } else {
                            (1.0 / cands.len() as f64).clamp(0.05, 0.85)
                        };
                        let conf = Confidence::new(conf_val)?;
                        let mut out = Vec::with_capacity(cands.len());
                        for cand_id in cands {
                            let inc_id = compact_inc_id(&format!(
                                "inc:{}:{}:{}->{}",
                                extracted.rel_path, rel.relation_type, rel.from_id, cand_id
                            ))?;
                            let prov = Provenance::new(
                                SourceRef::new(SourceKind::Code)
                                    .with_uri(&extracted.rel_path)?
                                    .with_source_local_id(&local_hint)?,
                                conf,
                            );
                            out.push(
                                Incidence::new(
                                    inc_id,
                                    space_id.clone(),
                                    from_id.clone(),
                                    cand_id,
                                    rel.relation_type.clone(),
                                    IncidenceOrientation::Directed,
                                )
                                .with_provenance(prov),
                            );
                        }
                        Ok(out)
                    } else if is_soft {
                        Ok(Vec::new())
                    } else {
                        let stub = make_unresolved_cell(space_id, &rel.relation_type, &local_hint)?;
                        let stub_id = stub.id.clone();
                        needed_stubs.entry(stub_id.clone()).or_insert(stub);
                        let inc_id = compact_inc_id(&format!(
                            "inc:{}:{}:{}->{}",
                            extracted.rel_path, rel.relation_type, rel.from_id, local_hint
                        ))?;
                        let prov = code_provenance(&extracted.rel_path, &local_hint)?;
                        Ok(vec![Incidence::new(
                            inc_id,
                            space_id.clone(),
                            from_id,
                            stub_id,
                            rel.relation_type.clone(),
                            IncidenceOrientation::Directed,
                        )
                        .with_provenance(prov)])
                    }
                }
                ResolveOutcome::Unresolved => {
                    if is_soft
                        || should_suppress_unresolved_stub(
                            caller_fam,
                            &rel.relation_type,
                            target,
                            &extracted.import_aliases,
                        )
                    {
                        return Ok(Vec::new());
                    }
                    let stub_label = if rel.relation_type == "calls" {
                        canonical_unresolved_label(target, &extracted.import_aliases)
                            .unwrap_or_else(|| local_hint.clone())
                    } else {
                        local_hint.clone()
                    };
                    let stub = make_unresolved_cell(space_id, &rel.relation_type, &stub_label)?;
                    let stub_id = stub.id.clone();
                    needed_stubs.entry(stub_id.clone()).or_insert(stub);
                    let inc_id = compact_inc_id(&format!(
                        "inc:{}:{}:{}->{}",
                        extracted.rel_path, rel.relation_type, rel.from_id, stub_label
                    ))?;
                    let prov = code_provenance(&extracted.rel_path, &stub_label)?;
                    Ok(vec![Incidence::new(
                        inc_id,
                        space_id.clone(),
                        from_id,
                        stub_id,
                        rel.relation_type.clone(),
                        IncidenceOrientation::Directed,
                    )
                    .with_provenance(prov)])
                }
            }
        }
    }
}

pub(crate) use crate::sync_sinks::{canonical_unresolved_label, is_stdlib_side_effect_sink};

fn is_known_stdlib_assoc_call(
    target_name: &str,
    import_aliases: &BTreeMap<String, String>,
) -> bool {
    let Some((ty, meth)) = target_name.split_once("::") else {
        return false;
    };
    if let Some(aliased) = import_aliases.get(ty) {
        if !is_external_stdlib_path_for_family(aliased, "rust") {
            return false;
        }
    }
    matches!(
        (ty, meth),
        ("String", "new" | "from" | "with_capacity")
            | ("Vec", "new" | "from" | "with_capacity")
            | ("VecDeque", "new" | "with_capacity")
            | ("BTreeMap", "new" | "from")
            | ("BTreeSet", "new" | "from")
            | ("HashMap", "new" | "from" | "with_capacity")
            | ("HashSet", "new" | "from" | "with_capacity")
            | ("Path", "new")
            | ("PathBuf", "new" | "from")
            | ("Arc", "new")
            | ("Rc", "new")
            | ("Box", "new")
            | ("Mutex", "new")
            | ("RwLock", "new")
            | (
                "Duration",
                "new" | "from_secs" | "from_millis" | "from_micros" | "from_nanos" | "ZERO"
            )
    )
}

pub(crate) fn should_suppress_unresolved_stub(
    caller_fam: &str,
    relation_type: &str,
    target: &SymbolRefTarget,
    import_aliases: &BTreeMap<String, String>,
) -> bool {
    if !matches!(relation_type, "calls" | "imports") {
        return false;
    }
    let expanded = if !target.name.contains("::") {
        import_aliases
            .get(&target.name)
            .cloned()
            .unwrap_or_else(|| target.name.clone())
    } else {
        expand_leading_module_alias(&target.name, import_aliases)
    };
    if relation_type == "calls"
        && is_stdlib_side_effect_sink(
            &expanded,
            &target.name,
            target.receiver_type_hint.as_deref(),
        )
    {
        return false;
    }
    if is_external_stdlib_path_for_family(&expanded, caller_fam) {
        return true;
    }
    if relation_type != "calls" {
        return false;
    }
    if is_known_stdlib_assoc_call(&target.name, import_aliases) {
        return true;
    }
    if caller_fam == "rust"
        && !target.name.contains("::")
        && !import_aliases.contains_key(&target.name)
        && matches!(
            target.name.as_str(),
            "Ok" | "Err" | "Some" | "None" | "drop"
        )
    {
        return true;
    }
    // Untyped method calls cannot bind in `resolve_call` for generic names, so suppressing
    // them guarantees 100% incremental-vs-fresh parity (R1).
    if target.is_method_call
        && target.receiver_type_hint.is_none()
        && !target.is_self_call
        && !target.name.contains("::")
        && is_generic_method_name(&target.name)
    {
        return true;
    }
    // Suppress generic stdlib/prelude methods on explicitly known pure stdlib
    // receivers when not shadowed by a local import alias (R1).
    if target.is_method_call && !target.name.contains("::") {
        if let Some(recv) = target.receiver_type_hint.as_deref() {
            let shadowed = import_aliases
                .get(recv)
                .is_some_and(|a| !is_external_stdlib_path_for_family(a, caller_fam));
            if !shadowed
                && matches!(
                    recv,
                    "Option"
                        | "Result"
                        | "String"
                        | "Vec"
                        | "VecDeque"
                        | "BTreeMap"
                        | "BTreeSet"
                        | "HashMap"
                        | "HashSet"
                )
                && is_generic_method_name(&target.name)
            {
                return true;
            }
        }
    }
    false
}

fn hint_key(target: &SymbolRefTarget) -> String {
    if !target.name.contains("::") {
        if let Some(ref ty) = target.receiver_type_hint {
            return format!("{ty}::{}", target.name);
        }
    }
    target.name.clone()
}

pub(crate) fn make_unresolved_cell(
    space_id: &Id,
    relation_type: &str,
    symbol_name: &str,
) -> Result<Cell> {
    let cell_id = Id::new(format!("unresolved:{relation_type}:{symbol_name}"))?;
    let prov = Provenance::new(
        SourceRef::new(SourceKind::Code)
            .with_uri(UNRESOLVED_SOURCE_URI)?
            .with_source_local_id(symbol_name)?,
        Confidence::new(0.5)?,
    );
    Ok(Cell::new(cell_id, space_id.clone(), 0, "code.unresolved")
        .with_label(symbol_name)
        .with_provenance(prov))
}
