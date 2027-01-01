//! What each tool answers about a small repository.

use std::collections::BTreeSet;
use std::fs;

use aletheia_egregore::code_search::Embed;
use aletheia_egregore::engine::extract::{Extractor, Repository};
use aletheia_egregore::engine::store::schema::{Index, KEY};
use aletheia_egregore::engine::store::{
    Batch, NodeLabel, NodeRef, Store, ValidTime, Value as Stored,
};
use aletheia_egregore::engine::tools::questions::{self, Reads, Sample};
use aletheia_egregore::engine::tools::{
    Asked, AtQuestion, BrowseQuery, CodeVectors, Cursors, Followed, RadiusQuestion, RangeQuestion,
    VectorError, blast_radius, browse_nodes, generation, node_neighbors, range_radius, symbol_at,
    symbol_context,
};
use aletheia_egregore::ir::EmbeddingModel;
use aletheia_egregore::redaction::redact_code_graph_nodes;
use serde_json::{Value, json};

use super::compare;

const MANIFEST: &str = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";

const LIB: &str = "\
pub mod pets;
mod helper;

/// Says hello.
pub fn hello(name: &str) -> String {
    helper::polite(name)
}

pub fn lonely() {}

#[cfg(test)]
mod tests {
    use super::hello;

    #[test]
    fn says_hello() {
        assert_eq!(hello(\"cat\"), \"dear cat\");
    }
}
";

const HELPER: &str = "\
pub fn polite(name: &str) -> String {
    format!(\"dear {name}\")
}
";

const PETS: &str = "\
use crate::hello;

pub trait Pet {
    fn name(&self) -> String;
}

pub struct Cat {
    pub age: u8,
}

impl Pet for Cat {
    fn name(&self) -> String {
        hello(\"cat\")
    }
}

pub struct Dog;

impl Dog {
    pub fn name(&self) -> String {
        String::new()
    }
}

pub fn young() -> Cat {
    Cat { age: 1 }
}

pub fn called<T>(pet: &T) -> String {
    pet.name()
}
";

struct Demo {
    dir: tempfile::TempDir,
    store: Store,
    _data: tempfile::TempDir,
}

const fn at(seconds: i64) -> ValidTime {
    ValidTime::from_seconds(seconds)
}

impl Demo {
    fn new() -> Self {
        let data = tempfile::tempdir().unwrap();
        let demo = Self {
            dir: tempfile::tempdir().unwrap(),
            store: Store::open(data.path()).unwrap(),
            _data: data,
        };
        demo.put("Cargo.toml", MANIFEST);
        demo.put("src/lib.rs", LIB);
        demo.put("src/helper.rs", HELPER);
        demo.put("src/pets.rs", PETS);
        demo.scan("demo", 10);
        demo
    }

    fn put(&self, path: &str, text: &str) {
        let path = self.dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn scan(&self, name: &str, seconds: i64) {
        let repository = Repository::of(self.dir.path(), Some(name));
        Extractor::new(&self.store, repository)
            .scan(self.dir.path(), at(seconds))
            .unwrap();
    }

    fn radius(&self, handle: &str) -> Value {
        blast_radius(
            &self.store,
            &RadiusQuestion {
                handle,
                depth: None,
                repo: None,
            },
        )
        .unwrap()
    }

    fn at(&self, question: &AtQuestion<'_>) -> Value {
        symbol_at(&self.store, question).unwrap()
    }

    fn browse(&self, query: &BrowseQuery<'_>) -> Value {
        browse_nodes(&self.store, query).unwrap()
    }

    fn query(&self, text: &str) -> Value {
        let asked = Asked {
            text: Some(text),
            ..Asked::default()
        };
        Cursors::default().query(&self.store, &asked).unwrap()
    }
}

fn names(rows: &Value) -> Vec<&str> {
    let rows = rows.as_array().unwrap().iter();
    rows.map(|row| row["name"].as_str().unwrap_or_default())
        .collect()
}

fn code(answer: &Value) -> &str {
    assert_eq!(answer["ok"], false, "{answer}");
    answer["error"]["code"].as_str().unwrap()
}

mod the_queries {
    use super::*;

    /// The index that a plan reads, or `None` when it reads a whole label.
    fn index(plan: &str) -> Option<&str> {
        let scan = plan.lines().find(|line| line.contains("Scan "))?;
        let key = scan.split_once("key=")?.1;
        key.split([',', ']']).next()
    }

    #[test]
    fn each_one_reads_what_it_says() {
        let demo = Demo::new();
        for question in questions::all() {
            let with: Vec<(&str, Stored)> = question
                .parameters
                .iter()
                .map(|(name, sample)| match sample {
                    Sample::Text => (*name, Stored::from("a")),
                    Sample::Integer => (*name, Stored::from(1)),
                })
                .collect();
            let plan = demo.store.explain(question.text, &with).unwrap();
            let label = question.text.split([':', ')']).nth(1).unwrap();
            let label = NodeLabel::from_name(label).unwrap();
            match question.reads {
                Reads::Index(property) => {
                    assert_eq!(index(&plan), Some(property), "{}\n{plan}", question.text);
                    let has_index = property == KEY
                        || label
                            .properties()
                            .iter()
                            .any(|known| known.name == property && known.index != Index::None);
                    assert!(has_index, "{label:?} has no index of {property}");
                }
                Reads::WholeCode(why) => assert!(!why.is_empty()),
            }
        }
    }

    #[test]
    fn the_repositories_are_all_those_of_the_label() {
        let demo = Demo::new();
        demo.scan("other", 20);
        demo.scan("third", 30);
        let ask = |question: questions::Question| {
            let found = demo.store.ask(question.text, &[]).unwrap();
            let mut found: Vec<(String, bool)> = found
                .iter()
                .map(|repo| (repo.key().to_owned(), repo.live))
                .collect();
            found.sort();
            found
        };
        let all = ask(questions::REPOS);
        assert_eq!(all.len(), 3);
        assert_eq!(all, ask(questions::every(NodeLabel::Repo)));

        // `View` drops a deleted one itself.
        let mut batch = Batch::new(at(40));
        batch
            .remove(NodeRef::new(NodeLabel::Repo, all[0].0.as_str()))
            .unwrap();
        demo.store.apply(&batch).unwrap();
        let left = ask(questions::REPOS);
        assert_eq!(left[0], (all[0].0.clone(), false));
        assert_eq!(left[1..], all[1..]);
        assert_eq!(left, ask(questions::every(NodeLabel::Repo)));
    }

    #[test]
    fn a_scan_of_a_label_is_no_index() {
        let demo = Demo::new();
        let plan = demo
            .store
            .explain("MATCH (s:Symbol) WHERE s.kind CONTAINS 'x' RETURN s", &[])
            .unwrap();
        assert_eq!(index(&plan), None, "{plan}");
    }
}

mod radius {
    use super::*;

    #[test]
    fn it_has_the_callers_the_importers_and_the_tests() {
        let demo = Demo::new();
        let answer = demo.radius("hello");
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(answer["target_type"], "symbol");
        let code = &answer["code"];
        let callers = names(&code["direct_callers"]);
        assert!(callers.contains(&"tests::says_hello"), "{callers:?}");
        assert!(
            callers.iter().any(|name| name.ends_with("name")),
            "{callers:?}"
        );
        assert_eq!(names(&code["direct_callees"]), ["helper::polite"]);
        let importers = code["referencing_files"].as_array().unwrap();
        assert!(
            importers.iter().any(|row| {
                row["relation"] == "IMPORTS" && row["repo_relative_path"] == "src/pets.rs"
            }),
            "{importers:?}"
        );
        assert_eq!(names(&answer["tests"]["covering"]), ["tests::says_hello"]);
        assert_eq!(answer["counts"]["untested_symbols"], 0);
    }

    #[test]
    fn a_row_says_where_the_call_is() {
        let demo = Demo::new();
        let answer = demo.radius("helper::polite");
        let caller = &answer["code"]["direct_callers"][0];
        assert_eq!(caller["name"], "hello");
        assert_eq!(caller["resolution"], "resolved");
        assert_eq!(caller["site_lines"], json!([6]));
        assert_eq!(caller["hop"], 1);
        // `says_hello` calls `hello`, so it is two calls away.
        assert_eq!(answer["tests"]["covering"][0]["hop"], 2);
    }

    #[test]
    fn a_guess_never_mixes_with_a_proven_call() {
        let demo = Demo::new();
        let answer = demo.radius("pets::called");
        let code = &answer["code"];
        assert_eq!(code["direct_callees"], json!([]));
        let guesses = code["possible_callees"].as_array().unwrap();
        assert!(guesses.len() >= 2, "{guesses:?}");
        assert!(guesses.iter().all(|row| row["resolution"] == "ambiguous"));
        assert_eq!(answer["counts"]["possible_callees"], guesses.len());
        assert!(guesses[0]["choices"].as_u64().unwrap() >= 2);

        let dog = demo.radius("pets::Dog::name");
        assert_eq!(dog["code"]["direct_callers"], json!([]), "{dog}");
        // The cat declares a `name` too. That is no call of this one.
        assert_eq!(names(&dog["code"]["possible_callers"]), ["pets::called"]);

        // Only the text links this call to the dog, so it comes after a guess
        // with the same evidence.
        demo.put(
            "src/pets.rs",
            &format!(
                "{PETS}\npub fn asked(cat: &Cat) -> String {{\n    <Cat as Pet>::name(cat)\n}}\n"
            ),
        );
        demo.scan("demo", 20);
        let dog = demo.radius("pets::Dog::name");
        let guesses = &dog["code"]["possible_callers"];
        assert_eq!(names(guesses), ["pets::called", "pets::asked"]);
        assert_eq!(guesses[1]["resolution"], "text_match");
    }

    /// The names and the evidence of the possible callers, in their order.
    fn possible(answer: &Value) -> Vec<(&str, &str)> {
        let rows = answer["code"]["possible_callers"].as_array().unwrap();
        rows.iter()
            .map(|row| {
                let text = |name: &str| row[name].as_str().unwrap();
                (text("name"), text("evidence"))
            })
            .collect()
    }

    /// Callers of a method `purr`. By path, the worst guess comes first.
    fn purring() -> Demo {
        let demo = Demo::new();
        demo.put(
            "src/lib.rs",
            "pub mod a_far;\npub mod b_import;\npub mod c_named;\npub mod d_home;\n",
        );
        let call = |name: &str| format!("pub fn {name}<T>(x: &T) {{ x.purr(); }}\n");
        demo.put("src/a_far.rs", &call("far"));
        demo.put(
            "src/b_import.rs",
            &format!("use crate::d_home::Lynx;\n{}", call("imports")),
        );
        demo.put(
            "src/c_named.rs",
            "pub fn names<T>(x: &T) { let _: Option<crate::d_home::Lynx> = None; x.purr(); }\n\
             pub fn beside<T>(x: &T) { x.purr(); }\n",
        );
        demo.put(
            "src/d_home.rs",
            &format!(
                "pub struct Lynx;\nimpl Lynx {{\n    pub fn purr(&self) {{}}\n}}\n\
                 pub struct Puma;\nimpl Puma {{\n    pub fn purr(&self) {{}}\n}}\n{}\
                 pub trait Tame {{\n    fn sit(&self);\n}}\n\
                 pub fn sits<T: Tame>(x: &T) {{ x.sit(); }}\n",
                call("home")
            ),
        );
        demo.put(
            "a_tool/Cargo.toml",
            &MANIFEST.replace("\"demo\"", "\"a_tool\""),
        );
        // `Lynxes` is another name.
        demo.put(
            "a_tool/src/lib.rs",
            &format!("pub struct Lynxes;\n{}", call("other_crate")),
        );
        demo.scan("demo", 20);
        demo
    }

    #[test]
    fn the_guess_with_the_best_evidence_comes_first() {
        let demo = purring();
        let answer = demo.radius("d_home::Lynx::purr");
        assert_eq!(
            possible(&answer),
            [
                ("c_named::names", "caller_names_owner"),
                ("d_home::home", "same_file"),
                ("b_import::imports", "file_names_owner"),
                ("c_named::beside", "file_names_owner"),
                ("a_far::far", "same_crate"),
                ("other_crate", "name_only"),
            ]
        );
        assert_eq!(answer["counts"]["possible_callers"], 6);
    }

    #[test]
    fn a_guess_about_a_file_has_its_best_evidence() {
        let demo = purring();
        let answer = demo.radius("src/d_home.rs");
        let code = &answer["code"]["possible_callers"];
        assert_eq!(code[0]["name"], "c_named::names", "{code}");
        assert_eq!(code[0]["evidence"], "caller_names_owner");
        // It names one of the two types, so that is the guess.
        let lynx = demo.radius("d_home::Lynx::purr");
        assert_eq!(code[0]["anchor_id"], lynx["anchors"][0]["record_id"]);
    }

    #[test]
    fn a_method_of_a_trait_is_owned_by_the_trait() {
        let demo = purring();
        demo.put(
            "src/a_far.rs",
            "pub fn near<T>(x: &T) { x.sit(); }\n\
             pub fn tames<T>(x: &T) { let _: Option<&dyn crate::d_home::Tame> = None; x.sit(); }\n",
        );
        demo.put(
            "src/z_far.rs",
            "pub struct Rock;\nimpl Rock {\n    pub fn sit(&self) {}\n}\n",
        );
        demo.scan("demo", 30);
        let answer = demo.radius("d_home::sit");
        let guesses = possible(&answer);
        assert!(
            guesses.contains(&("a_far::tames", "caller_names_owner")),
            "{guesses:?}"
        );
        assert!(
            guesses.contains(&("a_far::near", "file_names_owner")),
            "{guesses:?}"
        );
    }

    #[test]
    fn a_possible_callee_has_no_evidence() {
        let demo = Demo::new();
        let answer = demo.radius("pets::called");
        let callees = answer["code"]["possible_callees"].as_array().unwrap();
        assert!(callees.iter().all(|row| row.get("evidence").is_none()));
    }

    #[test]
    fn a_guess_covers_each_symbol_that_it_can_mean() {
        let demo = Demo::new();
        // `x.fur()` can mean both methods, and the file has both. The second
        // test is in the file itself.
        demo.put(
            "src/fur.rs",
            "pub struct Lynx;\nimpl Lynx {\n    pub fn fur(&self) {}\n}\n\
             pub struct Puma;\nimpl Puma {\n    pub fn fur(&self) {}\n}\n",
        );
        demo.put(
            "src/lib.rs",
            &format!(
                "pub mod fur;\n{}",
                LIB.replace(
                    "    #[test]\n",
                    "    fn soft<T>(x: &T) { x.fur(); }\n    #[test]\n    fn is_soft() { soft(&1); }\n    #[test]\n",
                )
            ),
        );
        demo.scan("demo", 20);
        let answer = demo.radius("src/fur.rs");
        assert_eq!(
            answer["tests"]["untested_symbols"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["name"].as_str().unwrap().ends_with("fur"))
                .count(),
            0,
            "{answer}"
        );
        let covering = answer["tests"]["covering"].as_array().unwrap();
        let of_test: BTreeSet<&str> = covering
            .iter()
            .filter(|row| row["name"] == "tests::is_soft")
            .map(|row| row["anchor_id"].as_str().unwrap())
            .collect();
        assert_eq!(of_test.len(), 2, "{covering:?}");
    }

    #[test]
    fn a_guess_can_come_after_a_proven_call() {
        let demo = Demo::new();
        // Test, then a guess to `wrap`, then a proven call of `polish`.
        demo.put(
            "src/fur.rs",
            "pub fn polish() {}\npub struct Lynx;\nimpl Lynx {\n    \
             pub fn wrap(&self) { polish(); }\n}\n\
             pub struct Puma;\nimpl Puma {\n    pub fn wrap(&self) {}\n}\n",
        );
        let lib = LIB.replace(
            "    #[test]\n",
            "    fn soft<T>(x: &T) { x.wrap(); }\n    #[test]\n    fn is_soft() { soft(&1); }\n    #[test]\n",
        );
        demo.put("src/lib.rs", &format!("pub mod fur;\n{lib}"));
        demo.scan("demo", 20);
        let answer = demo.radius("fur::polish");
        let covering = &answer["tests"]["covering"];
        assert_eq!(
            names(covering),
            ["tests::soft", "tests::is_soft"],
            "{answer}"
        );
        assert_eq!(covering[0]["path_resolution"], "ambiguous");
        assert_eq!(covering[1]["hop"], 3);
        assert_eq!(answer["counts"]["untested_symbols"], 0);
    }

    #[test]
    fn a_file_stands_for_what_is_in_it() {
        let demo = Demo::new();
        let answer = demo.radius("src/lib.rs");
        assert_eq!(answer["target_type"], "file");
        assert!(names(&answer["tests"]["untested_symbols"]).contains(&"lonely"));
        assert_eq!(names(&answer["tests"]["covering"]), ["tests::says_hello"]);
        assert_eq!(answer["anchors"][0]["span"]["start_line"], 1);
        assert_eq!(demo.radius("demo/src/lib.rs")["anchors"], answer["anchors"]);
    }

    #[test]
    fn a_new_field_breaks_a_full_literal() {
        let demo = Demo::new();
        let answer = demo.radius("pets::Cat");
        let made = &answer["code"]["construction_sites"][0];
        assert_eq!(made["name"], "pets::young");
        assert_eq!(made["e0063_risk"], true);
    }

    #[test]
    fn a_record_id_works_as_a_handle() {
        let demo = Demo::new();
        let answer = demo.radius("hello");
        let id = answer["anchors"][0]["record_id"].as_str().unwrap();
        assert_eq!(demo.radius(id)["anchors"], answer["anchors"]);
        let key = id.strip_prefix("Symbol:").unwrap();
        let old = format!("codegraph:v12:{key}{}", "0".repeat(32));
        assert_eq!(demo.radius(&old)["anchors"], answer["anchors"]);
    }

    #[test]
    fn a_handle_that_names_nothing_says_why() {
        let demo = Demo::new();
        let missing = demo.radius("polite");
        assert_eq!(code(&missing), "no_match");
        assert_eq!(missing["error"]["suggestions"][0]["name"], "helper::polite");
        assert_eq!(code(&demo.radius("")), "unsupported_handle");
        assert_eq!(
            code(&demo.radius("codegraph:v1:short")),
            "unsupported_handle"
        );
        assert_eq!(code(&demo.radius("Commit:abc")), "unsupported_handle");

        demo.put("src/lib.rs", &LIB.replace("pub fn lonely() {}\n", ""));
        demo.scan("demo", 20);
        assert_eq!(code(&demo.radius("lonely")), "stale_handle");
    }

    #[test]
    fn two_repositories_need_a_choice() {
        let demo = Demo::new();
        demo.scan("other", 20);
        assert_eq!(code(&demo.radius("hello")), "ambiguous_handle");
        let ask = |repo| {
            blast_radius(
                &demo.store,
                &RadiusQuestion {
                    handle: "hello",
                    depth: None,
                    repo: Some(repo),
                },
            )
            .unwrap()
        };
        let answer = ask("other");
        assert_eq!(answer["anchors"].as_array().unwrap().len(), 1);
        assert_eq!(answer["anchors"][0]["repo_relative_path"], "src/lib.rs");
        assert_eq!(code(&ask("nobody")), "unknown_repository_selector");
    }

    #[test]
    fn code_that_is_not_asked_for_hides_no_module() {
        let demo = Demo::new();
        // In the other repository, `pets` is a function and no module. It ends at
        // byte 16, and the module at byte 13.
        let text = LIB.replace("pub mod pets;", "pub fn pets() {}");
        demo.put("src/lib.rs", &text);
        fs::remove_file(demo.dir.path().join("src/pets.rs")).unwrap();
        demo.scan("other", 20);
        let ask = |repo| {
            blast_radius(
                &demo.store,
                &RadiusQuestion {
                    handle: "pets",
                    depth: None,
                    repo: Some(repo),
                },
            )
            .unwrap()
        };
        assert_eq!(ask("demo")["anchors"][0]["span"]["end_byte"], 13);
        assert_eq!(ask("other")["anchors"][0]["span"]["end_byte"], 16);

        // The deleted function does not hide the module that came in its place.
        demo.put("src/lib.rs", LIB);
        demo.put("src/pets.rs", PETS);
        demo.scan("other", 30);
        assert_eq!(ask("other")["anchors"][0]["span"]["end_byte"], 13);
    }

    #[test]
    fn it_says_what_a_scan_says() {
        let demo = Demo::new();
        let graph = aletheia_egregore::scan_repository_with_override(demo.dir.path(), Some("demo"))
            .unwrap();
        let mut records = graph.records().to_vec();
        redact_code_graph_nodes(&mut records);
        let old = compare::Old::new(&records, &demo.store).unwrap();
        for handle in old.sample(1_000) {
            for depth in 1..=3 {
                let wrong = old.differences(&demo.store, handle, depth).unwrap();
                assert!(wrong.is_empty(), "{}", wrong.join("\n"));
            }
        }
        let handles = old.sample(1_000);
        for wrong in [
            compare::others::symbols(&records, &demo.store, 1_000).unwrap(),
            compare::others::browsing(&records, &demo.store).unwrap(),
            compare::others::neighbors(&records, &demo.store, handles).unwrap(),
            compare::others::searched_texts(&records, &demo.store).unwrap(),
        ] {
            assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        }
    }
}

mod one_symbol {
    use super::*;

    #[test]
    fn its_context_has_the_symbol_and_its_file() {
        let demo = Demo::new();
        let answer = symbol_context(&demo.store, "hello", None).unwrap();
        assert_eq!(answer["ok"], true, "{answer}");
        let facts = answer["source_facts"].as_array().unwrap();
        assert_eq!(facts.len(), 2);
        assert_eq!(facts[0]["doc"], "Says hello.");
        assert_eq!(facts[0]["symbol_kind"], "function");
        assert_eq!(facts[1]["kind"], "File");
        assert_eq!(answer["topology_edges"][0]["label"], "CONTAINS");
        assert_eq!(facts[0]["valid_time"], "1970-01-01T00:00:10Z");
    }

    #[test]
    fn a_shared_name_is_never_picked() {
        let demo = Demo::new();
        demo.scan("other", 20);
        let answer = symbol_context(&demo.store, "hello", None).unwrap();
        assert_eq!(code(&answer), "ambiguous_symbol");
        let candidates = answer["error"]["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2);
        let id = candidates[0]["record_id"].as_str().unwrap();
        let picked = symbol_context(&demo.store, "hello", Some(id)).unwrap();
        assert_eq!(picked["source_facts"][0]["record_id"], id);
        // Both repositories have this place.
        let place = candidates[0]["file_span_handle"].as_str().unwrap();
        let unclear = symbol_context(&demo.store, "hello", Some(place)).unwrap();
        assert_eq!(code(&unclear), "no_match");
    }

    #[test]
    fn a_place_picks_a_symbol() {
        let demo = Demo::new();
        let place = "src/helper.rs:1-3";
        let answer = symbol_context(&demo.store, "", Some(place)).unwrap();
        assert_eq!(answer["symbol_name"], "helper::polite", "{answer}");
    }

    #[test]
    fn a_name_that_names_nothing_says_so() {
        let demo = Demo::new();
        let answer = symbol_context(&demo.store, "polite", None).unwrap();
        assert_eq!(code(&answer), "no_match");
        assert_eq!(answer["error"]["suggestions_total"], 1);
        let empty = symbol_context(&demo.store, " ", None).unwrap();
        assert_eq!(code(&empty), "missing_argument");
    }
}

mod the_past {
    use super::*;

    /// `hello` moves three lines down at 20 s, and is gone at 30 s.
    fn moved() -> Demo {
        let demo = Demo::new();
        demo.put(
            "src/lib.rs",
            &format!("//! One.\n//! Two.\n//! Three.\n{LIB}"),
        );
        demo.scan("demo", 20);
        demo.put("src/lib.rs", "pub mod pets;\nmod helper;\n");
        demo.scan("demo", 30);
        demo
    }

    #[test]
    fn a_symbol_is_where_it_was() {
        let demo = moved();
        let line = |time| {
            let answer = demo.at(&AtQuestion {
                name: "hello",
                as_of: Some(time),
                ..AtQuestion::default()
            });
            assert_eq!(answer["ok"], true, "{answer}");
            answer["symbol"]["span"]["start_line"].as_u64().unwrap()
        };
        assert_eq!(
            line("1970-01-01T00:00:25Z") - line("1970-01-01T00:00:15Z"),
            3
        );
    }

    #[test]
    fn deleted_code_is_no_answer_and_the_answer_says_when() {
        let demo = moved();
        let ask = |time| {
            demo.at(&AtQuestion {
                name: "hello",
                as_of: Some(time),
                ..AtQuestion::default()
            })
        };
        let gone = ask("1970-01-01T00:00:35Z");
        assert_eq!(code(&gone), "no_match");
        let message = gone["error"]["message"].as_str().unwrap();
        assert!(message.contains("since 1970-01-01T00:00:30Z"), "{message}");
        assert_eq!(code(&ask("1970-01-01T00:00:05Z")), "no_match");
        let context = symbol_context(&demo.store, "hello", None).unwrap();
        assert_eq!(code(&context), "no_match");
        assert!(
            context["error"]["message"]
                .as_str()
                .unwrap()
                .contains("no longer")
        );
    }

    #[test]
    fn what_the_store_knew_is_another_question() {
        let demo = Demo::new();
        let ask = |tx: &str| {
            demo.at(&AtQuestion {
                name: "hello",
                tx_as_of: Some(tx),
                ..AtQuestion::default()
            })
        };
        // The code is of 1970, but the store learned it now.
        assert_eq!(code(&ask("2020-01-01T00:00:00Z")), "no_match");
        let now = ask("2100-01-01T00:00:00Z");
        assert_eq!(now["ok"], true, "{now}");
        assert_eq!(now["selector"]["kind"], "tx_as_of");
        let learned = now["symbol"]["transaction_time"].as_str().unwrap();
        assert!(learned > "2026", "{learned}");
        assert!(
            now["symbol"]["repository_id"]
                .as_str()
                .unwrap()
                .starts_with("Repo:")
        );
    }

    #[test]
    fn wrong_arguments_are_refused() {
        let demo = Demo::new();
        let ask = |commit, as_of, tx_as_of| {
            code(&demo.at(&AtQuestion {
                name: "hello",
                commit,
                as_of,
                tx_as_of,
                candidate: None,
            }))
            .to_owned()
        };
        assert_eq!(ask(None, None, None), "bad_request");
        assert_eq!(ask(Some("abc"), Some("x"), None), "bad_request");
        assert_eq!(ask(Some("abc"), None, Some("x")), "unsupported_combination");
        assert_eq!(ask(None, Some("yesterday"), None), "invalid_timestamp");
        assert_eq!(ask(None, None, Some("yesterday")), "invalid_timestamp");
        assert_eq!(ask(Some("abc"), None, None), "no_match");
        assert_eq!(ask(Some("not a sha"), None, None), "no_match");
    }

    #[test]
    fn a_commit_gives_the_time() {
        use aletheia_egregore::engine::store::{Batch, NodeRef, Properties};
        let demo = moved();
        let repo = Repository::of(demo.dir.path(), Some("demo")).node();
        let mut batch = Batch::new(at(40));
        for (sha, time) in [("abc1", 10), ("abc2", 20)] {
            batch
                .put(
                    NodeRef::new(NodeLabel::Commit, sha),
                    Properties::from([
                        ("sha", Stored::from(sha)),
                        ("repo", Stored::from(repo.key.as_str())),
                        ("time", Stored::from(at(time).micros())),
                    ]),
                )
                .unwrap();
        }
        demo.store.apply(&batch).unwrap();
        let ask = |commit| {
            demo.at(&AtQuestion {
                name: "hello",
                commit: Some(commit),
                ..AtQuestion::default()
            })
        };
        assert_eq!(code(&ask("abc")), "ambiguous_commit_prefix");
        let first = ask("ABC1");
        assert_eq!(first["symbol"]["git_commit"], "abc1", "{first}");
        assert_eq!(first["selector"]["kind"], "commit");
    }
}

mod the_explorer {
    use super::*;

    #[test]
    fn pages_hold_each_node_once() {
        let demo = Demo::new();
        let mut seen = BTreeSet::new();
        let mut after: Option<String> = None;
        let total = loop {
            let page = demo.browse(&BrowseQuery {
                after: after.as_deref(),
                limit: Some(7),
                ..BrowseQuery::default()
            });
            for row in page["nodes"].as_array().unwrap() {
                assert!(seen.insert(row["id"].as_str().unwrap().to_owned()));
            }
            match page["next_after"].as_str() {
                Some(next) => after = Some(next.to_owned()),
                None => break page["total"].as_u64().unwrap(),
            }
        };
        assert_eq!(seen.len() as u64, total);
    }

    #[test]
    fn a_filter_gives_the_same_pages_as_no_filter() {
        let demo = Demo::new();
        demo.put("src/lib.rs", &LIB.replace("pub fn lonely() {}\n", ""));
        demo.scan("demo", 20);
        let plain = demo.browse(&BrowseQuery {
            kind: Some("Symbol"),
            ..BrowseQuery::default()
        });
        let scoped = demo.browse(&BrowseQuery {
            kind: Some("Symbol"),
            repo: Some("demo"),
            ..BrowseQuery::default()
        });
        assert_eq!(plain["nodes"], scoped["nodes"]);
        assert_eq!(plain["total"], scoped["total"]);
        assert!(names(&plain["nodes"]).contains(&"lonely"));
    }

    #[test]
    fn deleted_code_is_found_and_marked() {
        let demo = Demo::new();
        let lonely = BrowseQuery {
            text: Some("lonely"),
            kind: Some("Symbol"),
            ..BrowseQuery::default()
        };
        let before = demo.browse(&lonely)["nodes"][0].clone();
        assert_eq!(before["status"], "live");
        demo.put("src/lib.rs", &LIB.replace("pub fn lonely() {}\n", ""));
        demo.scan("demo", 20);
        let answer = demo.browse(&lonely);
        assert_eq!(answer["total"], 1);
        let row = &answer["nodes"][0];
        assert_eq!(row["status"], "deleted");
        assert_eq!(row["blast_radius"], false);
        for field in ["id", "path", "repo", "span", "name"] {
            assert_eq!(row[field], before[field], "{field}");
        }
        let id = row["id"].as_str().unwrap();
        let answer = node_neighbors(&demo.store, id, None).unwrap();
        assert_eq!(answer["node"], *row);
        assert_eq!(answer["labels"]["incoming"]["CONTAINS"], 1);
        assert_eq!(answer["deleted_counts"], answer["counts"]);
        assert_eq!(answer["incoming"][0]["status"], "deleted");
        assert_eq!(answer["incoming"][0]["node"]["status"], "live");
    }

    #[test]
    fn a_text_is_found_in_any_case() {
        let demo = Demo::new();
        let answer = demo.browse(&BrowseQuery {
            text: Some("HELPER"),
            kind: Some("Symbol"),
            ..BrowseQuery::default()
        });
        assert!(names(&answer["nodes"]).contains(&"helper::polite"));
        assert!(answer["kinds"]["File"].as_u64().unwrap() >= 1);
        let nothing = demo.browse(&BrowseQuery {
            text: Some("no such thing"),
            ..BrowseQuery::default()
        });
        assert_eq!(nothing["outcome"], "no_match");
    }

    #[test]
    fn a_node_has_its_links() {
        let demo = Demo::new();
        let page = demo.browse(&BrowseQuery {
            text: Some("helper::polite"),
            kind: Some("Symbol"),
            ..BrowseQuery::default()
        });
        let id = page["nodes"][0]["id"].as_str().unwrap();
        let answer = node_neighbors(&demo.store, id, None).unwrap();
        assert_eq!(answer["node"]["versions"], 1);
        assert_eq!(answer["fields"]["kind"], "function");
        assert_eq!(answer["labels"]["incoming"]["CALLS"], 1);
        let incoming = answer["incoming"].as_array().unwrap();
        let caller = incoming.iter().find(|row| row["label"] == "CALLS").unwrap();
        assert_eq!(caller["node"]["name"], "hello");
        assert_eq!(
            code(&node_neighbors(&demo.store, "", None).unwrap()),
            "missing_argument"
        );
        assert_eq!(
            code(&node_neighbors(&demo.store, "Symbol:x", None).unwrap()),
            "no_match"
        );
        let one = node_neighbors(&demo.store, id, Some(1)).unwrap();
        assert_eq!(one["incoming"].as_array().unwrap().len(), 1);
        assert_eq!(one["counts"], answer["counts"]);
    }
}

mod an_own_question {
    use super::*;

    fn rows(answer: &Value) -> Vec<Value> {
        assert_eq!(answer["ok"], true, "{answer}");
        answer["rows"].as_array().unwrap().clone()
    }

    fn ask_aql(demo: &Demo, text: &str) -> Value {
        let asked = Asked {
            text: Some(text),
            language: Some("aql"),
            ..Asked::default()
        };
        Cursors::default().query(&demo.store, &asked).unwrap()
    }

    #[test]
    fn a_row_has_only_the_columns_of_the_question() {
        let demo = Demo::new();
        let hello = "MATCH (s:Symbol) WHERE s.name = 'hello' RETURN ";
        let path = "demo/src/lib.rs";
        for (columns, row) in [
            ("s.path", json!({ "s.path": path })),
            ("s.path AS p", json!({ "p": path })),
            (
                "s.path AS p, s.name",
                json!({ "p": path, "s.name": "hello" }),
            ),
            ("(s.path)", json!({ "s.path": path })),
            ("s.nothing", json!({ "s.nothing": null })),
        ] {
            let answer = demo.query(&format!("{hello}{columns}"));
            assert_eq!(rows(&answer), [row], "{columns}");
        }
        let calls = "MATCH (a:Symbol {name: 'hello'})-[:CALLS]->(b:Symbol) RETURN b.name";
        assert_eq!(
            rows(&demo.query(calls)),
            [json!({ "b.name": "helper::polite" })]
        );
        let with = "MATCH (s:Symbol) WHERE s.name = 'hello' WITH s AS t RETURN t.name";
        assert_eq!(rows(&demo.query(with)), [json!({ "t.name": "hello" })]);
    }

    #[test]
    fn a_whole_node_has_the_name_of_its_column() {
        let demo = Demo::new();
        for (columns, name) in [("s", "s"), ("s AS it", "it"), ("*", "s")] {
            let answer = demo.query(&format!(
                "MATCH (s:Symbol) WHERE s.name = 'hello' RETURN {columns}"
            ));
            let rows = rows(&answer);
            assert_eq!(rows.len(), 1, "{answer}");
            assert_eq!(rows[0].as_object().unwrap().len(), 1, "{answer}");
            assert_eq!(rows[0][name]["name"], "hello", "{answer}");
        }
        let both = demo.query("MATCH (s:Symbol) WHERE s.name = 'hello' RETURN s, s.name AS n");
        let both = rows(&both);
        assert_eq!(both[0]["s"]["name"], "hello", "{both:?}");
        assert_eq!(both[0]["n"], "hello", "{both:?}");
        let none = demo.query(
            "MATCH (s:Symbol) WHERE s.name = 'lonely' OPTIONAL MATCH (s)-[:CALLS]->(b) RETURN b",
        );
        assert_eq!(rows(&none), [json!({ "b": null })]);
    }

    #[test]
    fn distinct_compares_the_columns() {
        let demo = Demo::new();
        let of = |answer: &Value, name: &str| -> Vec<String> {
            let rows = rows(answer).into_iter();
            rows.map(|row| row[name].as_str().unwrap().to_owned())
                .collect()
        };
        let every = of(&demo.query("MATCH (s:Symbol) RETURN s.path"), "s.path");
        let paths: Vec<String> = BTreeSet::from_iter(every.clone()).into_iter().collect();
        assert!(paths.len() > 2 && every.len() > paths.len(), "{every:?}");

        let distinct = "MATCH (s:Symbol) RETURN DISTINCT s.path";
        let mut found = of(&demo.query(distinct), "s.path");
        found.sort();
        assert_eq!(found, paths);
        // `SKIP` and `LIMIT` count the rows that are left.
        for (page, expected) in [
            ("", &paths[..]),
            (" SKIP 1", &paths[1..]),
            (" LIMIT 2", &paths[..2]),
            (" SKIP 1 LIMIT 1", &paths[1..2]),
            (" LIMIT 0", &[]),
        ] {
            let text = format!("{distinct} AS p ORDER BY p{page}");
            assert_eq!(of(&demo.query(&text), "p"), expected, "{text}");
            let text = format!("{distinct} ORDER BY s.path{page}");
            assert_eq!(of(&ask_aql(&demo, &text), "s.path"), expected, "{text}");
        }
        // Two nodes are two rows, even when a column of both is the same.
        let nodes = demo.query("MATCH (s:Symbol) RETURN DISTINCT s, s.path");
        assert_eq!(rows(&nodes).len(), every.len());
    }

    #[test]
    fn distinct_goes_on_over_the_pages() {
        let demo = Demo::new();
        let text = "MATCH (s:Symbol) RETURN DISTINCT s.path";
        let all = rows(&demo.query(text));
        let cursors = Cursors::default();
        let mut found = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let asked = Asked {
                text: cursor.is_none().then_some(text),
                cursor: cursor.as_deref(),
                limit: Some(1),
                ..Asked::default()
            };
            let page = cursors.query(&demo.store, &asked).unwrap();
            found.extend(rows(&page));
            cursor = page["cursor"].as_str().map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(found, all);
    }

    #[test]
    fn aql_names_its_columns_too() {
        let demo = Demo::new();
        let hello = "MATCH (s:Symbol {name: 'hello'}) RETURN ";
        let path = "demo/src/lib.rs";
        let answer = ask_aql(&demo, &format!("{hello}s.path AS p, s.name"));
        assert_eq!(rows(&answer), [json!({ "p": path, "s.name": "hello" })]);
        let node = rows(&ask_aql(&demo, &format!("{hello}s")));
        assert_eq!(node[0]["s"]["name"], "hello", "{node:?}");
        let calls = "MATCH (a:Symbol {name: 'hello'})-[r:CALLS]->(b:Symbol) RETURN ";
        let row = rows(&ask_aql(&demo, &format!("{calls}a.name")));
        assert_eq!(row, [json!({ "a.name": "hello" })]);
        let row = rows(&ask_aql(&demo, &format!("{calls}a.name, b.name AS b")));
        assert_eq!(row, [json!({ "a.name": "hello", "b": "helper::polite" })]);
        let link = rows(&ask_aql(&demo, &format!("{calls}r")));
        assert_eq!(link[0]["r"]["label"], "CALLS", "{link:?}");
        let count = rows(&ask_aql(&demo, "MATCH (f:File) RETURN COUNT(*)"));
        assert_eq!(count, [json!({ "count": 3 })]);
        let all = rows(&ask_aql(&demo, "MATCH (f:File)"));
        assert_eq!(all.len(), 3);
        assert_eq!(
            code(&ask_aql(&demo, &format!("{hello}score"))),
            "query_refused"
        );
    }

    #[test]
    fn a_column_that_no_row_can_have_is_refused() {
        let demo = Demo::new();
        for text in [
            // The database would read these from another node, or leave them out.
            "MATCH (s:Symbol) RETURN x.name",
            "MATCH (s:Symbol) RETURN x",
            "MATCH (s:Symbol) RETURN x.name, count(s)",
            "MATCH (s:Symbol) RETURN toLower(s.name)",
            "MATCH (s:Symbol) RETURN 1",
            "MATCH (a:Symbol)-[:CALLS]->(b:Symbol) RETURN *",
            "MATCH (a:Symbol) OPTIONAL MATCH (a)-[:CALLS]->(b) RETURN a.name",
            "MATCH (a:Symbol) OPTIONAL MATCH (a)-[:CALLS]->(b) RETURN a.name, count(b)",
            // Two columns, one name.
            "MATCH (s:Symbol) RETURN s.name AS x, s.path AS x",
        ] {
            let answer = demo.query(text);
            assert_eq!(answer["ok"], false, "{text}: {answer}");
            assert_eq!(code(&answer), "query_refused", "{text}");
        }
    }

    #[test]
    fn the_rows_that_the_database_names_stay_as_they_were() {
        let demo = Demo::new();
        let count = demo.query("MATCH (s:Symbol) RETURN s.path, count(s) AS n ORDER BY n DESC");
        let first = &rows(&count)[0];
        assert!(
            first["s.path"].is_string() && first["n"].is_i64(),
            "{first}"
        );
        let two =
            "MATCH (a:Symbol)-[r:CALLS]->(b:Symbol) WHERE a.name = 'hello' RETURN a, r, b.name";
        let two = &rows(&demo.query(two))[0];
        assert_eq!(two["a"]["name"], "hello", "{two}");
        assert_eq!(two["r"]["label"], "CALLS", "{two}");
        assert_eq!(two["b.name"], "helper::polite", "{two}");
        let list = rows(&demo.query("UNWIND [1, 1, 2] AS x RETURN DISTINCT x"));
        assert_eq!(list, [json!({ "x": 1 }), json!({ "x": 2 })]);
        let plan = demo.query("EXPLAIN MATCH (s:Symbol) RETURN s.name");
        assert!(rows(&plan)[0]["plan"].is_string(), "{plan}");
        let unnamed = rows(&demo.query("MATCH (:File) RETURN count(*) AS n"));
        assert_eq!(unnamed, [json!({ "n": 3 })]);
    }

    #[test]
    fn it_returns_values_and_nodes() {
        let demo = Demo::new();
        let answer = demo.query(
            "MATCH (a:Symbol)-[:CALLS]->(b:Symbol) WHERE b.name = 'helper::polite' \
             RETURN a.name, a.path",
        );
        assert_eq!(answer["ok"], true, "{answer}");
        let rows = answer["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["a.name"], "hello", "{rows:?}");
        let node = demo.query("MATCH (s:Symbol) WHERE s.name = 'hello' RETURN s");
        let text = node.to_string();
        assert!(text.contains("\"name\":\"hello\""), "{text}");
        assert!(text.contains("Symbol:"), "{text}");
        let count = demo.query("MATCH (f:File) RETURN count(f) AS files");
        assert_eq!(count["rows"][0]["files"], 3, "{count}");
    }

    #[test]
    fn a_parameter_and_aql_work() {
        let demo = Demo::new();
        let ask = |asked: &Asked<'_>| Cursors::default().query(&demo.store, asked).unwrap();
        let with = json!({ "name": "hello" });
        let answer = ask(&Asked {
            text: Some("MATCH (s:Symbol) WHERE s.name = $name RETURN s.path"),
            parameters: Some(&with),
            ..Asked::default()
        });
        assert_eq!(answer["rows"].as_array().unwrap().len(), 1, "{answer}");
        let aql = Asked {
            text: Some("MATCH (s:Symbol {name: 'hello'}) RETURN s"),
            language: Some("AQL"),
            ..Asked::default()
        };
        assert_eq!(ask(&aql)["rows"].as_array().unwrap().len(), 1);
        let both = Asked {
            parameters: Some(&with),
            ..aql
        };
        assert_eq!(code(&ask(&both)), "bad_request");
        let other = Asked {
            language: Some("sql"),
            ..aql
        };
        assert_eq!(code(&ask(&other)), "bad_request");
    }

    #[test]
    fn it_never_writes() {
        let demo = Demo::new();
        let before = demo.store.totals();
        for text in [
            "CREATE (s:Symbol {key: 'x'})",
            "MATCH (s:Symbol) SET s.name = 'x'",
            "MATCH (s:Symbol) DETACH DELETE s",
            "MATCH (s:Symbol) WHERE s.live = true DELETE s RETURN s",
            "MERGE (s:Symbol {key: 'x'}) RETURN s",
            "MATCH (s:Symbol) REMOVE s.name",
            "PROFILE MATCH (s:Symbol) DELETE s",
            "/* a */ match (s:Symbol) /* b */ detach delete s",
        ] {
            let answer = demo.query(text);
            assert_eq!(answer["ok"], false, "{text}: {answer}");
        }
        assert_eq!(demo.store.totals(), before);
        assert_eq!(
            code(&demo.query("CREATE (s:Symbol {key: 'x'})")),
            "read_only"
        );
        assert_eq!(code(&demo.query("what is this")), "query_refused");
    }

    #[test]
    fn an_answer_says_that_the_store_changed() {
        let demo = Demo::new();
        let cursors = Cursors::default();
        let ask = |text, cursor: Option<&str>| {
            let asked = Asked {
                text,
                cursor,
                limit: Some(1),
                ..Asked::default()
            };
            cursors.query(&demo.store, &asked).unwrap()
        };
        let first = ask(Some("MATCH (s:Symbol) RETURN s"), None);
        assert_eq!(first["store_changed"], false);
        let same = ask(None, first["cursor"].as_str());
        assert_eq!(same["store_changed"], false);
        demo.put("src/new.rs", "pub fn new_one() {}\n");
        demo.scan("demo", 20);
        let later = ask(None, same["cursor"].as_str());
        assert_eq!(later["store_changed"], true, "{later}");
    }

    #[test]
    fn a_page_is_never_larger_than_its_limit() {
        let demo = Demo::new();
        let cursors = Cursors::default();
        let ask = |text: Option<&str>, cursor: Option<&str>| {
            let asked = Asked {
                text,
                cursor,
                ..Asked::default()
            };
            cursors.query(&demo.store, &asked).unwrap()
        };
        // The store keeps about 4,000 characters of the code of a function.
        let body = "    hello(\"cat\");\n".repeat(400);
        let functions: Vec<String> = (0..90)
            .map(|index| format!("pub fn long{index}() {{\n{body}}}\n"))
            .collect();
        demo.put("src/long.rs", &functions.concat());
        demo.scan("demo", 20);
        let all = "MATCH (s:Symbol) WHERE s.path = 'demo/src/long.rs' RETURN s";

        let mut page = ask(Some(all), None);
        let mut names = BTreeSet::new();
        let mut pages = 0;
        loop {
            assert_eq!(page["ok"], true, "{}", page["error"]);
            // A comma stands between two rows.
            assert!(page["rows"].to_string().chars().count() < 200_100);
            for row in page["rows"].as_array().unwrap() {
                assert!(names.insert(row.to_string()));
            }
            pages += 1;
            let Some(cursor) = page["cursor"].as_str() else {
                break;
            };
            page = ask(None, Some(cursor));
        }
        assert_eq!((names.len(), pages), (90, 3));

        let one = "MATCH (s:Symbol) RETURN collect(s.source) AS sources";
        assert_eq!(code(&ask(Some(one), None)), "row_too_large");
    }

    #[test]
    fn a_cursor_goes_on_where_the_page_ended() {
        let demo = Demo::new();
        let cursors = Cursors::default();
        let text = "MATCH (s:Symbol) RETURN s.key";
        let all = demo.query(text)["rows"].as_array().unwrap().clone();
        let ask = |text, cursor: Option<&str>| {
            let asked = Asked {
                text,
                cursor,
                limit: Some(5),
                ..Asked::default()
            };
            cursors.query(&demo.store, &asked).unwrap()
        };
        let mut page = ask(Some(text), None);
        let mut found = page["rows"].as_array().unwrap().clone();
        let first = page["cursor"].as_str().unwrap().to_owned();
        while let Some(cursor) = page["cursor"].as_str() {
            page = ask(None, Some(cursor));
            assert_eq!(page["ok"], true, "{page}");
            found.extend(page["rows"].as_array().unwrap().clone());
        }
        assert_eq!(found, all);
        assert_eq!(code(&ask(None, Some(&first))), "cursor_gone");
        assert_eq!(code(&ask(None, Some("x"))), "cursor_gone");
        assert_eq!(
            code(&ask(Some(text), Some(&first))),
            "unsupported_combination"
        );
    }

    /// `eg mcp` opens a new copy after a change of the store.
    #[test]
    fn a_cursor_of_an_old_copy_reads_nothing_from_a_new_one() {
        let demo = Demo::new();
        let start = |cursors: &Cursors, text| {
            let asked = Asked {
                text: Some(text),
                limit: Some(1),
                ..Asked::default()
            };
            let answer = cursors.query(&demo.store, &asked).unwrap();
            answer["cursor"].as_str().unwrap().to_owned()
        };
        let (old, new) = (Cursors::default(), Cursors::default());
        let first = start(&old, "MATCH (s:Symbol) RETURN s.key");
        start(&new, "MATCH (f:File) RETURN f.key");
        let asked = Asked {
            cursor: Some(&first),
            ..Asked::default()
        };
        let answer = new.query(&demo.store, &asked).unwrap();
        assert_eq!(code(&answer), "cursor_gone", "{answer}");
    }

    #[test]
    fn few_queries_stay_open() {
        let demo = Demo::new();
        let cursors = Cursors::default();
        let open = || {
            let asked = Asked {
                text: Some("MATCH (s:Symbol) RETURN s.key"),
                limit: Some(1),
                ..Asked::default()
            };
            let answer = cursors.query(&demo.store, &asked).unwrap();
            answer["cursor"].as_str().unwrap().to_owned()
        };
        let opened: Vec<String> = (0..9).map(|_| open()).collect();
        let go_on = |cursor: &str| {
            let asked = Asked {
                cursor: Some(cursor),
                limit: Some(1),
                ..Asked::default()
            };
            cursors.query(&demo.store, &asked).unwrap()
        };
        assert_eq!(code(&go_on(&opened[0])), "cursor_gone");
        assert_eq!(go_on(&opened[1])["ok"], true);
        assert_eq!(go_on(&opened[8])["ok"], true);
    }

    #[test]
    fn without_a_question_it_lists_what_there_is() {
        let demo = Demo::new();
        let answer = Cursors::default()
            .query(&demo.store, &Asked::default())
            .unwrap();
        assert_eq!(answer["nodes"]["Symbol"]["name"], "text, ordered index");
        assert!(answer["links"]["CALLS"].is_object());
        let with = json!({ "name": "hello" });
        let example = Asked {
            text: answer["example"].as_str(),
            parameters: Some(&with),
            ..Asked::default()
        };
        let answer = Cursors::default().query(&demo.store, &example).unwrap();
        assert!(!answer["rows"].as_array().unwrap().is_empty(), "{answer}");
    }
}

mod by_meaning {
    use std::sync::Mutex;

    use super::*;

    /// Texts with the same words get close vectors.
    #[derive(Default)]
    struct Words {
        texts: Mutex<Vec<String>>,
        broken: bool,
    }

    impl Embed for Words {
        fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
            if self.broken {
                return Err("out of words".to_owned());
            }
            let mut seen = self.texts.lock().unwrap();
            seen.extend(texts.iter().map(|text| (*text).to_owned()));
            drop(seen);
            let vector = |text: &&str| {
                let mut vector = vec![0.01_f32; 256];
                let words = text.split(|c: char| !c.is_alphanumeric());
                for word in words.filter(|word| !word.is_empty()) {
                    let sum: usize = word.bytes().map(usize::from).sum();
                    vector[sum % 256] += 1.0;
                }
                vector
            };
            Ok(texts.iter().map(vector).collect())
        }

        fn identity(&self) -> EmbeddingModel {
            EmbeddingModel {
                provider: "test".to_owned(),
                name: "words".to_owned(),
                version: "1".to_owned(),
                dim: 256,
                content_hash: "none".to_owned(),
            }
        }
    }

    #[test]
    fn it_finds_code_and_follows_the_store() {
        let demo = Demo::new();
        let model = Words::default();
        let vectors = CodeVectors::default();
        let ask = |query: &str| {
            vectors
                .search(&demo.store, &model, query, Some(3), None)
                .unwrap()
        };
        assert_eq!(code(&ask("dear")), "semantic_index_building");
        let first = vectors.follow(&demo.store, &model, |_| true).unwrap();
        assert!(first.complete && first.changed > 0, "{first:?}");
        let again = vectors.follow(&demo.store, &model, |_| true).unwrap();
        assert_eq!((again.changed, again.embedded), (0, 0));
        let answer = ask("src helper rs helper polite pub fn str String format dear");
        assert_eq!(answer["matches"][0]["name"], "helper::polite", "{answer}");
        assert_eq!(answer["coverage"]["state"], "ready");
        assert_eq!(answer["matches"][0]["repository"], "demo");

        demo.put(
            "src/helper.rs",
            "pub fn polite() {}\n\npub fn rude_words() {}\n",
        );
        demo.scan("demo", 20);
        model.texts.lock().unwrap().clear();
        vectors.follow(&demo.store, &model, |_| true).unwrap();
        // Only what changed got a new vector.
        let texts = model.texts.lock().unwrap().clone();
        assert!(
            texts.iter().all(|text| text.starts_with("src/helper.rs")),
            "{texts:?}"
        );
        let answer = ask("src helper rs helper rude_words pub fn rude_words");
        assert_eq!(answer["matches"][0]["name"], "helper::rude_words");
        demo.put("src/helper.rs", "pub fn polite() {}\n");
        demo.scan("demo", 30);
        // Its vector is still there, but the store has the last word.
        assert!(!names(&ask("rude_words")["matches"]).contains(&"helper::rude_words"));
    }

    #[test]
    fn a_pass_that_stops_goes_on_where_it_was() {
        let demo = Demo::new();
        let many: Vec<String> = (0..450)
            .map(|n| format!("pub fn many_{n}() {{}}"))
            .collect();
        let many = many.join("\n");
        demo.put("src/helper.rs", &format!("{HELPER}{many}"));
        demo.scan("demo", 20);
        let model = Words::default();
        let ask = |vectors: &CodeVectors| {
            let found = vectors.search(&demo.store, &model, "many_449", None, None);
            found.unwrap()
        };
        // Each pass stops after its first page. The store keeps what it did, so
        // also the next process goes on there.
        let first = CodeVectors::default();
        let part = first.follow(&demo.store, &model, |_| false).unwrap();
        assert!(!part.complete && part.changed > 0, "{part:?}");
        assert_eq!(ask(&first)["coverage"]["state"], "building");
        let mut changed = part.changed;
        let next = CodeVectors::default();
        loop {
            // Each pass goes past what is done, and stops after it did more.
            let more = |done: &Followed| done.changed == 0;
            let part = next.follow(&demo.store, &model, more).unwrap();
            changed += part.changed;
            if part.complete {
                break;
            }
        }
        assert!(changed >= 450, "{changed}");
        // The model got no text twice.
        let mut texts = model.texts.lock().unwrap().clone();
        let all = texts.len();
        texts.sort();
        texts.dedup();
        assert_eq!(texts.len(), all);
        assert_eq!(ask(&next)["coverage"]["state"], "ready");
        // To this model, two names with the same sum of digits are one.
        let best = ask(&next)["matches"][0]["name"].clone();
        assert!(
            best.as_str().unwrap().starts_with("helper::many_"),
            "{best}"
        );
    }

    /// A model with a name and a width, in which each word has a place.
    struct Other(&'static str, u32);

    impl Embed for Other {
        fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
            let words = Words::default().embed(texts)?;
            let short = |vector: Vec<f32>| vector[..self.1 as usize].to_vec();
            Ok(words.into_iter().map(short).collect())
        }

        fn identity(&self) -> EmbeddingModel {
            EmbeddingModel {
                name: self.0.to_owned(),
                dim: self.1,
                ..Words::default().identity()
            }
        }
    }

    #[test]
    fn a_store_takes_many_models_and_eight_widths() {
        let demo = Demo::new();
        let follow = |model: &dyn Embed| {
            let vectors = CodeVectors::default();
            vectors.follow(&demo.store, model, |_| true)
        };
        let count = |name| {
            let answer = CodeVectors::default();
            let model = Other(name, 128);
            let found = answer.search(&demo.store, &model, "polite", None, None);
            found.unwrap()
        };
        for name in ["a", "b", "c", "a"] {
            assert!(follow(&Other(name, 128)).unwrap().complete);
            let now = generation(&demo.store).unwrap().unwrap();
            assert_eq!((now.model.name.as_str(), now.complete), (name, true));
            let found = count(name);
            assert_eq!(found["ok"], true, "{name}: {found}");
            let rows = found["matches"].as_array().unwrap();
            let once: BTreeSet<&str> = rows
                .iter()
                .map(|row| row["record_id"].as_str().unwrap())
                .collect();
            assert!(!rows.is_empty(), "{found}");
            assert_eq!(rows.len(), once.len(), "no row of an older model: {found}");
        }
        for width in 120..127 {
            assert!(follow(&Other("a", width)).unwrap().complete);
        }
        // The ninth width has no place, and the vectors stay as they are.
        let full = follow(&Other("a", 127)).unwrap_err();
        assert!(matches!(
            full,
            VectorError::Widths {
                asked: 127,
                most: 8
            }
        ));
        let now = generation(&demo.store).unwrap().unwrap();
        assert_eq!((now.model.dim, now.complete), (126, true));
        // One that had a place has it still.
        assert!(follow(&Other("b", 128)).unwrap().complete);
    }

    #[test]
    fn a_model_that_does_not_work_does_not_take_the_place_of_one_that_does() {
        struct Broken;
        impl Embed for Broken {
            fn embed(&self, _: &[&str]) -> Result<Vec<Vec<f32>>, String> {
                Err("no such key".to_owned())
            }
            fn identity(&self) -> EmbeddingModel {
                Other("broken", 64).identity()
            }
        }

        let demo = Demo::new();
        let good = Words::default();
        let vectors = CodeVectors::default();
        vectors.follow(&demo.store, &good, |_| true).unwrap();
        let before = generation(&demo.store).unwrap();
        assert!(vectors.follow(&demo.store, &Broken, |_| true).is_err());
        assert_eq!(generation(&demo.store).unwrap(), before);
    }

    #[test]
    fn a_broken_model_is_an_answer() {
        let demo = Demo::new();
        let model = Words {
            broken: true,
            ..Words::default()
        };
        let vectors = CodeVectors::default();
        assert!(vectors.follow(&demo.store, &model, |_| true).is_err());
        let answer = vectors
            .search(&demo.store, &model, "x", None, None)
            .unwrap();
        assert_eq!(code(&answer), "embedding_model_unavailable");
    }
}

mod ranges {
    use aletheia_egregore::git_command::git;
    use aletheia_egregore::scan_repository_history_with_override;

    use super::*;

    struct History {
        demo: Demo,
        shas: Vec<String>,
    }

    impl History {
        /// A repository with no commit.
        fn empty() -> Self {
            let data = tempfile::tempdir().unwrap();
            let demo = Demo {
                dir: tempfile::tempdir().unwrap(),
                store: Store::open(data.path()).unwrap(),
                _data: data,
            };
            let history = Self {
                demo,
                shas: Vec::new(),
            };
            history.git(0, &["init", "-q", "-b", "trunk"]);
            history
        }

        /// The demo, a change of `hello`, one that only moves code, a new
        /// file, and the end of `lonely`.
        fn new() -> Self {
            let mut history = Self::empty();
            history.demo.put("Cargo.toml", MANIFEST);
            history.demo.put("src/lib.rs", LIB);
            history.demo.put("src/helper.rs", HELPER);
            history.demo.put("src/pets.rs", PETS);
            history.commit(100);
            let loud = LIB.replace(
                "helper::polite(name)",
                "helper::polite(name).to_uppercase()",
            );
            history.demo.put("src/lib.rs", &loud);
            history.commit(200);
            let moved = format!("//! One more line.\n{loud}");
            history.demo.put("src/lib.rs", &moved);
            history.commit(300);
            let more = moved.replace("mod helper;", "mod helper;\nmod more;");
            history.demo.put("src/lib.rs", &more);
            history.demo.put("src/more.rs", "pub fn more() {}\n");
            history.commit(400);
            history
                .demo
                .put("src/lib.rs", &more.replace("pub fn lonely() {}\n", ""));
            history.commit(500);
            history.replay();
            history
        }

        fn replay(&self) {
            let repository = Repository::of(self.demo.dir.path(), Some("demo"));
            Extractor::new(&self.demo.store, repository)
                .replay(self.demo.dir.path(), None, |_| true)
                .unwrap();
        }

        fn git(&self, time: i64, args: &[&str]) -> String {
            let date = format!("@{time} +0000");
            let output = git()
                .arg("-C")
                .arg(self.demo.dir.path())
                .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
                .args(args)
                .env("GIT_COMMITTER_DATE", &date)
                .env("GIT_AUTHOR_DATE", &date)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        }

        fn commit(&mut self, time: i64) {
            self.git(time, &["add", "-A"]);
            self.git(time, &["commit", "-q", "-m", "a change"]);
            self.shas.push(self.git(time, &["rev-parse", "HEAD"]));
        }

        fn ask(&self, range: &str) -> Value {
            let question = RangeQuestion {
                range,
                depth: None,
                repo: None,
            };
            range_radius(&self.demo.store, &question).unwrap()
        }

        fn between(&self, base: usize, head: usize) -> Value {
            let answer = self.ask(&format!("{}..{}", self.shas[base], self.shas[head]));
            assert_eq!(answer["ok"], true, "{answer}");
            answer
        }
    }

    #[test]
    fn a_change_leads_to_its_callers_and_tests() {
        let history = History::new();
        let answer = history.between(0, 1);
        assert_eq!(answer["target_type"], "range");
        assert_eq!(answer["range"]["commit_count"], 1);
        assert_eq!(names(&answer["anchors"]), ["hello"]);
        assert_eq!(answer["range"]["added_symbols"], json!([]));
        assert_eq!(names(&answer["tests"]["covering"]), ["tests::says_hello"]);
        assert_eq!(answer["query"]["range"]["base"], history.shas[0].as_str());
    }

    #[test]
    fn a_comment_that_moves_code_changes_nothing() {
        let history = History::new();
        let answer = history.between(1, 2);
        assert_eq!(answer["range"]["modified_symbols"], json!([]));
        assert_eq!(answer["range"]["modified_files"], json!([]));
        assert_eq!(answer["anchors"], json!([]));
        assert_eq!(answer["range"]["commit_count"], 1);
    }

    #[test]
    fn a_deleted_symbol_is_in_the_range_but_no_anchor() {
        let history = History::new();
        let answer = history.between(2, 4);
        assert_eq!(answer["range"]["commit_count"], 2);
        assert_eq!(names(&answer["anchors"]), ["more::more"]);
        let removed = answer["range"]["removed_symbols"].as_array().unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(answer["range"]["added_files"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_symbol_is_what_it_was_at_a_commit() {
        let history = History::new();
        let line = |commit: &str| {
            let answer = history.demo.at(&AtQuestion {
                name: "hello",
                commit: Some(commit),
                ..AtQuestion::default()
            });
            assert_eq!(answer["ok"], true, "{answer}");
            answer["symbol"]["span"]["start_line"].as_u64().unwrap()
        };
        assert_eq!(line(&history.shas[1]) + 1, line(&history.shas[2][..12]));
        let answer = history.demo.at(&AtQuestion {
            name: "hello",
            commit: Some(&history.shas[4]),
            ..AtQuestion::default()
        });
        // Its last change.
        assert_eq!(answer["symbol"]["git_commit"], history.shas[1].as_str());
    }

    #[test]
    fn it_says_what_the_old_history_says() {
        let history = History::new();
        let root = history.demo.dir.path();
        let graph = scan_repository_history_with_override(root, Some("demo")).unwrap();
        let shas = &history.shas;
        let pairs: Vec<(String, String)> = (0..shas.len())
            .flat_map(|base| (base + 1..shas.len()).map(move |head| (base, head)))
            .map(|(base, head)| (shas[base].clone(), shas[head].clone()))
            .collect();
        assert_eq!(pairs.len(), 10);
        let store = &history.demo.store;
        let wrong = compare::others::ranges(graph.records(), store, &pairs).unwrap();
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn a_wrong_range_says_why() {
        let history = History::new();
        let [one, two, ..] = &history.shas[..] else {
            panic!("the history has five commits");
        };
        let ask = |range: String| code(&history.ask(&range)).to_owned();
        for range in ["", "..", "a", "a..", "..a", "a...b", "a ..b"] {
            assert_eq!(ask(range.to_owned()), "malformed_range", "{range}");
        }
        assert_eq!(ask(format!("{two}..{one}")), "reversed_range");
        assert_eq!(ask(format!("{one}..{one}")), "identical_endpoints");
        assert_eq!(ask(format!("{one}..{}", "0".repeat(40))), "missing_commit");
        assert_eq!(ask(format!("{one}..HEAD")), "missing_commit");
    }

    #[test]
    fn many_commits_of_another_repository_hide_no_match() {
        use aletheia_egregore::engine::store::{Batch, NodeRef, Properties};
        let history = History::new();
        history.demo.scan("other", 600);
        let repo = Repository::of(history.demo.dir.path(), Some("other")).node();
        let short = &history.shas[0][..6];
        let mut batch = Batch::new(at(700));
        for number in 0..60 {
            // Each one comes before the commit of the demo.
            let sha = format!("{short}0000{number:02}");
            let properties = Properties::from([
                ("sha", Stored::from(sha.as_str())),
                ("repo", Stored::from(repo.key.as_str())),
                ("time", Stored::from(at(number).micros())),
            ]);
            let node = NodeRef::new(NodeLabel::Commit, sha.as_str());
            batch.put(node, properties).unwrap();
        }
        history.demo.store.apply(&batch).unwrap();
        let range = format!("{short}..{}", history.shas[1]);
        // The other end names the repository too.
        for repo in [Some("demo"), None] {
            let question = RangeQuestion {
                range: &range,
                depth: None,
                repo,
            };
            let answer = range_radius(&history.demo.store, &question).unwrap();
            assert_eq!(answer["ok"], true, "{answer}");
            assert_eq!(names(&answer["anchors"]), ["hello"]);
        }
    }

    #[test]
    fn a_deleted_symbol_of_a_repository_with_the_same_name_is_not_in_the_range() {
        let history = History::new();
        // `gone` ends in the range of the other history.
        let mut other = History::empty();
        other.demo.put("src/lib.rs", "pub fn gone() {}\n");
        other.commit(150);
        other.demo.put("src/lib.rs", "pub fn stays() {}\n");
        other.commit(350);
        let store = &history.demo.store;
        // The name comes from the path of the remote.
        let remotes =
            [(&history, "one.example"), (&other, "two.example")].map(|(history, host)| {
                let root = history.demo.dir.path();
                let remote = format!("https://{host}/ada/same");
                history.git(0, &["remote", "add", "origin", &remote]);
                let repository = Repository::of(root, None);
                Extractor::new(store, repository)
                    .replay(root, None, |_| true)
                    .unwrap();
                remote
            });
        let question = RangeQuestion {
            range: &format!("{}..{}", history.shas[1], history.shas[4]),
            depth: None,
            repo: Some(&remotes[0]),
        };
        let answer = range_radius(store, &question).unwrap();
        assert_eq!(answer["ok"], true, "{answer}");
        // Only `lonely`.
        let removed = answer["range"]["removed_symbols"].as_array().unwrap();
        assert_eq!(removed.len(), 1, "{removed:?}");
    }

    #[test]
    fn a_commit_of_two_repositories_needs_a_choice() {
        let history = History::new();
        let root = history.demo.dir.path();
        Extractor::new(&history.demo.store, Repository::of(root, Some("other")))
            .replay(root, None, |_| true)
            .unwrap();
        let range = format!("{}..{}", history.shas[0], history.shas[1]);
        let answer = history.ask(&range);
        assert_eq!(code(&answer), "repo_scope_required");
        let repos = answer["error"]["candidate_repositories"].as_array();
        assert_eq!(repos.unwrap().len(), 2);
        let question = RangeQuestion {
            range: &range,
            depth: None,
            repo: Some("other"),
        };
        let answer = range_radius(&history.demo.store, &question).unwrap();
        assert_eq!(names(&answer["anchors"]), ["hello"]);
    }
}
