//! Language-aware suggested test command formatter for `diff-impact`.

use crate::model::SelectedTest;
use std::collections::BTreeMap;

/// Groups selected tests by runner and emits runnable commands for Rust, Python, and Go.
pub(crate) fn build_suggested_test_commands(selected: &[SelectedTest]) -> Vec<String> {
    let mut cargo_by_scope: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut py_targets: Vec<String> = Vec::new();
    let mut py_by_mod: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut go_by_pkg: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for t in selected {
        let short = t.label.rsplit("::").next().unwrap_or(&t.label).to_owned();
        let rel = t.rel_path.as_deref();

        if let Some(p) = rel.filter(|p| p.ends_with(".py")) {
            let mod_path = py_module_path(p);
            if t.label.contains("::") {
                let target = format!("{mod_path}.{}", t.label.replace("::", "."));
                if !py_targets.contains(&target) {
                    py_targets.push(target);
                }
            } else {
                let list = py_by_mod.entry(mod_path).or_default();
                if !list.contains(&short) {
                    list.push(short);
                }
            }
            continue;
        }

        if let Some(p) = rel.filter(|p| p.ends_with(".go")) {
            let pkg = match p.rsplit_once('/') {
                Some((dir, _)) if !dir.is_empty() => format!("./{}", dir.trim_start_matches("./")),
                _ => ".".to_owned(),
            };
            let list = go_by_pkg.entry(pkg).or_default();
            if !list.contains(&short) {
                list.push(short);
            }
            continue;
        }

        let scope = match rel {
            Some(p) if p.ends_with(".rs") => rust_cargo_scope(p),
            None => String::new(),
            Some(_) => continue,
        };
        let list = cargo_by_scope.entry(scope).or_default();
        if !list.contains(&short) {
            list.push(short);
        }
    }

    let mut cmds = Vec::new();
    for (scope, names) in cargo_by_scope {
        let cmd = if names.len() == 1 {
            if scope.is_empty() {
                format!("cargo test {}", names[0])
            } else {
                format!("cargo test {scope} {}", names[0])
            }
        } else if scope.is_empty() {
            format!("cargo test -- {}", names.join(" "))
        } else {
            format!("cargo test {scope} -- {}", names.join(" "))
        };
        cmds.push(cmd);
    }

    if !py_targets.is_empty() {
        cmds.push(format!("python3 -m unittest {}", py_targets.join(" ")));
    }
    for (mod_path, names) in py_by_mod {
        let filters: Vec<String> = names.iter().map(|n| format!("-k {n}")).collect();
        cmds.push(format!(
            "python3 -m unittest {mod_path} {}",
            filters.join(" ")
        ));
    }

    for (pkg, names) in go_by_pkg {
        let pattern = if names.len() == 1 {
            format!("^{}$", names[0])
        } else {
            format!("^({})$", names.join("|"))
        };
        cmds.push(format!("go test {pkg} -run '{pattern}'"));
    }

    cmds
}

fn rust_cargo_scope(rel_path: &str) -> String {
    if let Some(rest) = rel_path.strip_prefix("crates/") {
        if let Some((pkg, _)) = rest.split_once('/') {
            return format!("-p {pkg}");
        }
    } else if let Some(rest) = rel_path.strip_prefix("tests/") {
        if let Some(stem) = rest.strip_suffix(".rs") {
            return format!("--test {stem}");
        }
    }
    String::new()
}

fn py_module_path(rel_path: &str) -> String {
    let trimmed = rel_path
        .trim_start_matches("./")
        .strip_suffix(".py")
        .unwrap_or(rel_path);
    trimmed.replace('/', ".")
}
