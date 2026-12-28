//! NON-PRODUCTION Prospect apparatus, never merges. Dumps the function symbols of
//! a repository and the uncut `possible_callers` of each, in the order of `blast_radius`.
//!
//! `prospect_dump ROOT SYMBOLS.jsonl ROWS.jsonl`

use std::io::Write;
use std::path::Path;

use aletheia_egregore::scan_repository;
use egregore_extract::{Extractor, Repository};
use egregore_store::{Store, ValidTime};
use egregore_tools::{RadiusQuestion, blast_radius};
use serde_json::{Value, json};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = Path::new(&args[0]);
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    Extractor::new(&store, Repository::of(root, None)).scan(root, ValidTime::now())?;
    let mut handles = Vec::new();
    let mut out = std::io::BufWriter::new(std::fs::File::create(&args[1])?);
    for record in scan_repository(root)?.records() {
        let v = serde_json::to_value(record)?;
        let kind = v["symbol_kind"].as_str().unwrap_or_default();
        if v["kind"] == "Symbol" && matches!(kind, "function" | "method" | "test") {
            serde_json::to_writer(&mut out, &v)?;
            out.write_all(b"\n")?;
            handles.push(v["id"].as_str().unwrap_or_default().to_owned());
        }
    }
    handles.sort();
    let mut out = std::io::BufWriter::new(std::fs::File::create(&args[2])?);
    for handle in &handles {
        let question = RadiusQuestion { handle, depth: Some(1), repo: None };
        let answer = blast_radius(&store, &question)?;
        let rows: Vec<Value> = answer["code"]["possible_callers"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| json!([r["record_id"], r["choices"]]))
            .collect();
        let ok = answer["ok"] == true;
        let row = json!({ "target": handle, "ok": ok, "rows": rows,
            "total": answer["counts"]["possible_callers"] });
        serde_json::to_writer(&mut out, &row)?;
        out.write_all(b"\n")?;
    }
    Ok(())
}
