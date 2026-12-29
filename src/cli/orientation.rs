use super::*;

/// Names, in text output, the rows whose repository the graph does not say.
const UNATTRIBUTED: &str = "unattributed";

pub(crate) fn query_orient_cmd(
    records: &[GraphRecord],
    repo_id: Option<&str>,
    limit: usize,
    depth: Option<usize>,
    format: OutputFormat,
) -> Result<()> {
    match query::orientation_map(records, repo_id, limit) {
        Ok(mut map) => {
            if let Some(depth) = depth {
                query::truncate_module_tree(&mut map.module_tree, depth);
            }
            match format {
                OutputFormat::Json => {
                    let envelope = serde_json::json!({
                        "ok": true,
                        "result": map,
                    });
                    println!("{}", serde_json::to_string_pretty(&envelope)?);
                }
                OutputFormat::Text => print_orientation_text(&map),
            }
            Ok(())
        }
        Err(query::OrientationError::EmptyGraph) => {
            let code = "empty_graph";
            let msg = "graph has zero code-graph nodes";
            match format {
                OutputFormat::Json => {
                    let envelope = serde_json::json!({
                        "ok": false,
                        "error": {
                            "code": code,
                            "message": msg
                        }
                    });
                    println!("{}", serde_json::to_string(&envelope)?);
                }
                OutputFormat::Text => {
                    eprintln!("Error: {msg}");
                }
            }
            std::process::exit(3);
        }
        Err(query::OrientationError::NoEntryPoints) => {
            let code = "no_entry_points";
            let msg = "no entry-point files found in the graph";
            match format {
                OutputFormat::Json => {
                    let envelope = serde_json::json!({
                        "ok": false,
                        "error": {
                            "code": code,
                            "message": msg
                        }
                    });
                    println!("{}", serde_json::to_string(&envelope)?);
                }
                OutputFormat::Text => {
                    eprintln!("Error: {msg}");
                }
            }
            std::process::exit(4);
        }
    }
}

fn print_orientation_text(map: &query::OrientationMap) {
    // One repository needs no name on each row; with several,
    // a path alone does not say which one it is in (#778).
    let owners: std::collections::BTreeSet<Option<&str>> = map
        .module_tree
        .iter()
        .map(|node| node.repository_id.as_deref())
        .collect();
    let several = owners.len() > 1;
    let row_owner = |repository: Option<&str>| {
        if several {
            format!(" [{}]", repository.unwrap_or(UNATTRIBUTED))
        } else {
            String::new()
        }
    };
    println!("Entry Points:");
    for ep in &map.entry_points {
        text_line!(
            "- {} ({}){}",
            ep.repo_relative_path,
            ep.record_id,
            row_owner(ep.repository.as_deref())
        );
    }
    println!("\nModule/File Tree:");
    let mut heading = None;
    for node in &map.module_tree {
        if several && heading != Some(&node.repository_id) {
            heading = Some(&node.repository_id);
            match (&node.repository, &node.repository_id) {
                (Some(name), Some(id)) => text_line!("Repository {name} ({id}):"),
                _ => println!("Repository {UNATTRIBUTED}:"),
            }
        }
        print_tree_node_text(node, usize::from(several));
    }
    println!("\nTop Referenced Symbols:");
    for (i, sym) in map.top_referenced_symbols.iter().enumerate() {
        let citation = sym.span.map_or_else(
            || " [no_span_module_level]".to_string(),
            |span| {
                let path = sym.repo_relative_path.as_deref().unwrap_or("");
                format!(" @ {path}:{}", span.start_line)
            },
        );
        text_line!(
            "{}. {} degree={}{} ({}){}",
            i + 1,
            sym.name,
            sym.inbound_degree,
            citation,
            sym.record_id,
            row_owner(sym.repository.as_deref())
        );
    }
}

pub(crate) fn print_tree_node_text(node: &query::ModuleTreeNode, indent: usize) {
    let indent_str = "  ".repeat(indent);
    let is_dir = matches!(node.kind, query::ModuleNodeKind::Directory);
    let suffix = if is_dir { "/" } else { "" };
    let citation = node.absent_handle_reason.as_ref().map_or_else(
        || {
            node.record_id.as_ref().map_or_else(
                || format!("@ {}", node.path),
                |id| format!("({id}) @ {}", node.path),
            )
        },
        |reason| {
            let reason_str = match reason {
                crate::citation_audit::AbsentHandleRule::NoSpanModuleLevel => {
                    "no_span_module_level"
                }
                crate::citation_audit::AbsentHandleRule::NoSpanDriftTargetUnresolved => {
                    "no_span_drift_target_unresolved"
                }
            };
            format!("[{reason_str}]")
        },
    );
    let elided = node
        .elided_files
        .map_or_else(String::new, |files| format!(", {files} files below"));
    text_line!(
        "{}- {}{} {} ({} symbols{})",
        indent_str,
        node.name,
        suffix,
        citation,
        node.symbol_count,
        elided
    );
    for child in &node.children {
        print_tree_node_text(child, indent + 1);
    }
}
