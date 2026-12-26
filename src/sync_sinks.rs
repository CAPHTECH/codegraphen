//! Canonicalization and classification of standard-library side-effect sinks
//! so `use`-aliases, globs, and `::std` prefixes remain visible to `verify` gates.

use crate::model::SymbolRefTarget;
use crate::sync_qualified::expand_leading_module_alias;
use std::collections::BTreeMap;

pub(crate) fn canonical_unresolved_label(
    target: &SymbolRefTarget,
    import_aliases: &BTreeMap<String, String>,
) -> Option<String> {
    let raw = target.name.trim_start_matches("::");
    let expanded = if !raw.contains("::") {
        if let Some(aliased) = import_aliases.get(raw) {
            aliased.trim_start_matches("::").to_owned()
        } else if !target.is_method_call {
            glob_stdlib_canonical(raw, import_aliases)?
        } else {
            return None;
        }
    } else {
        expand_leading_module_alias(raw, import_aliases)
    };
    let canon = canonicalize_sink_head(&expanded);
    is_stdlib_side_effect_sink(&canon, raw, target.receiver_type_hint.as_deref()).then_some(canon)
}

pub(crate) fn glob_stdlib_canonical(
    name: &str,
    import_aliases: &BTreeMap<String, String>,
) -> Option<String> {
    const FS_FNS: &[&str] = &[
        "write",
        "read",
        "read_to_string",
        "remove_file",
        "remove_dir",
        "remove_dir_all",
        "create_dir",
        "create_dir_all",
        "copy",
        "rename",
        "metadata",
        "canonicalize",
    ];
    const ENV_FNS: &[&str] = &[
        "var",
        "var_os",
        "vars",
        "set_var",
        "remove_var",
        "args",
        "current_dir",
    ];
    const PROC_FNS: &[&str] = &["exit", "abort"];
    const IO_FNS: &[&str] = &["stdin", "stdout", "stderr"];
    let table: &[(&str, &[&str])] = &[
        ("__glob__:std::fs", FS_FNS),
        ("__glob__:std::env", ENV_FNS),
        ("__glob__:std::process", PROC_FNS),
        ("__glob__:std::io", IO_FNS),
    ];
    for (key, fns) in table {
        if import_aliases.contains_key(*key) && fns.contains(&name) {
            let prefix = key.trim_start_matches("__glob__:");
            return Some(format!("{prefix}::{name}"));
        }
    }
    None
}

fn canonicalize_sink_head(path: &str) -> String {
    const HEAD_MAP: &[(&str, &str)] = &[
        ("SystemTime::", "std::time::SystemTime::"),
        ("Instant::", "std::time::Instant::"),
        ("Command::", "std::process::Command::"),
        ("OpenOptions::", "std::fs::OpenOptions::"),
        ("File::", "std::fs::File::"),
        ("TcpStream::", "std::net::TcpStream::"),
        ("TcpListener::", "std::net::TcpListener::"),
        ("UdpSocket::", "std::net::UdpSocket::"),
        ("fs::", "std::fs::"),
        ("env::", "std::env::"),
        ("process::", "std::process::"),
        ("net::", "std::net::"),
    ];
    let p = path.trim_start_matches("::");
    for (short, full) in HEAD_MAP {
        if let Some(rest) = p.strip_prefix(short) {
            return format!("{full}{rest}");
        }
    }
    p.to_owned()
}

pub(crate) fn is_stdlib_side_effect_sink(
    expanded: &str,
    raw_name: &str,
    receiver_type_hint: Option<&str>,
) -> bool {
    let exp = expanded.trim_start_matches("::");
    const PREFIXES: &[&str] = &[
        "std::fs",
        "std::env",
        "std::process",
        "std::net",
        "std::io",
        "std::time::SystemTime",
        "std::time::Instant",
        "std::thread::spawn",
        "std::thread::sleep",
    ];
    if PREFIXES
        .iter()
        .any(|p| exp == *p || exp.starts_with(&format!("{p}::")))
    {
        return true;
    }
    let is_sink_head = |h: &str| {
        matches!(
            h,
            "File"
                | "OpenOptions"
                | "DirEntry"
                | "ReadDir"
                | "Stdin"
                | "Stdout"
                | "Stderr"
                | "Command"
                | "SystemTime"
                | "Instant"
                | "TcpStream"
                | "TcpListener"
                | "UdpSocket"
                | "Child"
                | "BufReader"
                | "BufWriter"
                | "fs"
                | "env"
                | "process"
                | "net"
        )
    };
    receiver_type_hint.is_some_and(is_sink_head)
        || raw_name
            .trim_start_matches("::")
            .split_once("::")
            .is_some_and(|(h, _)| is_sink_head(h))
}
