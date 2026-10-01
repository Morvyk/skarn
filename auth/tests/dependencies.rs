//! 01 §8.1, contract §2 AUTH.1: skarn-auth links none of the crates that parse untrusted images
//! or talk to PipeWire, NVML or a calculator. Checked on the workspace's `Cargo.lock`, which lists
//! every dependency any feature could enable (dev-dependencies included), so what it leaves out
//! `cargo tree -p skarn-auth` leaves out too.

use std::collections::{BTreeMap, BTreeSet};

const FORBIDDEN: [&str; 5] = ["image", "resvg", "pipewire", "fend-core", "nvml-wrapper"];

/// `name` → the names of its dependencies, for every package of the lock file.
fn lock_graph(text: &str) -> BTreeMap<String, Vec<String>> {
    let mut graph: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut name = None;
    let mut in_deps = false;
    for line in text.lines() {
        let line = line.trim();
        if line == "[[package]]" {
            name = None;
            in_deps = false;
        } else if let Some(value) = line.strip_prefix("name = ") {
            let value = value.trim_matches('"').to_string();
            graph.entry(value.clone()).or_default();
            name = Some(value);
        } else if line.starts_with("dependencies = [") {
            in_deps = !line.ends_with(']');
        } else if in_deps && line == "]" {
            in_deps = false;
        } else if in_deps {
            // `"name"` or `"name 1.2.3"` or `"name 1.2.3 (registry+…)"`.
            let dep = line.trim_end_matches(',').trim_matches('"');
            let dep = dep.split(' ').next().unwrap_or(dep).to_string();
            if let Some(name) = &name {
                graph.entry(name.clone()).or_default().push(dep);
            }
        }
    }
    graph
}

fn closure(graph: &BTreeMap<String, Vec<String>>, root: &str) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut stack = vec![root.to_string()];
    while let Some(name) = stack.pop() {
        if seen.insert(name.clone()) {
            stack.extend(graph.get(&name).into_iter().flatten().cloned());
        }
    }
    seen
}

#[test]
fn skarn_auth_links_no_decoder_pipewire_nvml_or_calculator() {
    let lock = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../Cargo.lock");
    let graph = lock_graph(&std::fs::read_to_string(lock).unwrap());
    let deps = closure(&graph, "skarn-auth");
    assert!(deps.contains("skarn-panel-proto") && deps.contains("tokio"), "{deps:?}");
    for name in FORBIDDEN {
        assert!(!deps.contains(name), "skarn-auth depends on {name}");
    }
    // The check itself sees these crates where they are.
    assert!(closure(&graph, "skarn").contains("resvg"));
    assert!(closure(&graph, "xdg-desktop-portal-skarn").contains("pipewire"));
}
