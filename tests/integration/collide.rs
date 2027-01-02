//! Integration tests for `eg collide`, driven through the real binary over
//! real Git repositories. `rustc` says whether a merge really breaks.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;

const MANIFEST: &str = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

const LIB: &str = "\
macro_rules! loud {
    ($value:expr) => {
        $value
    };
}

pub mod other;
pub mod shop;
pub mod till;
";

const SHOP: &str = "\
/// What a shop sells.
pub struct Item {
    pub price: u32,
    pub name: String,
}

pub enum Payment {
    Cash,
    Card(u32),
}

pub trait Printer {
    fn print(&self) -> String;
}

pub trait Scale {
    fn weigh(&self) -> u32;
    fn zero(&self);
}

pub struct Pair(pub u8, pub u8);

impl Item {
    pub fn named(name: String) -> Item {
        Item { price: 1, name }
    }

    pub fn taxed(&self, rate: u32) -> u32 {
        self.price * rate
    }
}

pub fn total(items: &[Item]) -> u32 {
    items.iter().map(|item| item.price).sum()
}

pub const LIMIT: u32 = 10;

pub static COLOURS: [&str; 3] = [
    \"red\",
    \"blue\",
    \"white\",
];
";

/// Items with names that the shop has too, or gets.
const OTHER: &str = "\
pub enum Coupon {
    Voucher,
    Stamp,
}

pub trait Cutter {
    fn cut(&self, deep: u32);
}

pub struct Tag {
    pub size: u8,
}

impl Tag {
    pub fn named(size: u8, _much: bool) -> Tag {
        Tag { size }
    }
}
";

const TILL: &str = "\
use crate::shop::Item;

pub fn first(items: &[Item]) -> Option<&Item> {
    items.first()
}
";

struct Fixture {
    temp: tempfile::TempDir,
    repo: PathBuf,
}

fn succeeded(output: &Output, what: &str) -> String {
    assert!(
        output.status.success(),
        "{what}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

impl Fixture {
    /// A repository whose `main` has the shop and `files`.
    fn new(files: &[(&str, &str)]) -> Self {
        let temp = tempfile::tempdir().expect("temp dir");
        let repo = temp.path().join("repo");
        fs::create_dir_all(&repo).expect("repo dir");
        let fixture = Self { temp, repo };
        fixture.git(&["init", "-q", "-b", "main"]);
        for (key, value) in [
            ("user.email", "test@example.invalid"),
            ("user.name", "Test"),
            ("commit.gpgsign", "false"),
            ("core.autocrlf", "false"),
        ] {
            fixture.git(&["config", key, value]);
        }
        let start = [
            ("Cargo.toml", MANIFEST),
            ("src/lib.rs", LIB),
            ("src/other.rs", OTHER),
            ("src/shop.rs", SHOP),
            ("src/till.rs", TILL),
        ];
        for (path, text) in start.iter().chain(files) {
            fixture.write(path, text);
        }
        fixture.commit("start");
        fixture
    }

    fn git(&self, args: &[&str]) -> String {
        let output = aletheia_egregore::git_command::git()
            .arg("-C")
            .arg(&self.repo)
            .args(args)
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .stdin(Stdio::null())
            .output()
            .expect("git should run");
        succeeded(&output, &format!("git {args:?}"))
    }

    fn write(&self, path: &str, text: &str) {
        let target = self.repo.join(path);
        fs::create_dir_all(target.parent().expect("parent")).expect("parent dir");
        fs::write(target, text).expect("write file");
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
    }

    /// Makes `branch` from `main` with `edits`: in a file, a text and what
    /// replaces it. An empty text adds to the end of the file.
    fn branch(&self, branch: &str, edits: &[Edit]) {
        self.git(&["checkout", "-q", "-b", branch, "main"]);
        for (path, from, to) in edits {
            let old = fs::read_to_string(self.repo.join(path)).unwrap_or_default();
            let new = if from.is_empty() {
                format!("{old}{to}")
            } else {
                assert!(old.contains(from), "{path} has no {from:?}");
                old.replacen(from, to, 1)
            };
            self.write(path, &new);
        }
        self.commit(branch);
        self.git(&["checkout", "-q", "main"]);
    }

    fn eg(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_eg"))
            .arg("collide")
            .args(args)
            .arg("--repo-path")
            .arg(&self.repo)
            .current_dir(self.temp.path())
            .output()
            .expect("eg should run")
    }

    fn answer(&self, revisions: &[&str]) -> Value {
        let mut args = revisions.to_vec();
        args.extend(["--format", "json"]);
        let output = self.eg(&args);
        let text = succeeded(&output, "eg collide");
        let answer: Value = serde_json::from_str(&text).expect("json");
        assert_eq!(answer["ok"], true);
        answer["result"].clone()
    }

    /// The breaks of `left` and `right`.
    fn breaks(&self) -> Vec<Value> {
        let answer = self.answer(&["left", "right"]);
        rows(&answer["pairs"][0]["breaks"])
    }

    /// Checks that a scan of `branch` gives the record that `place` names.
    fn scans_to(&self, branch: &str, place: &Value) {
        self.git(&["checkout", "-q", branch]);
        let graph = self.temp.path().join("graph.jsonl");
        let scan = Command::new(env!("CARGO_BIN_EXE_eg"))
            .arg("scan")
            .arg(&self.repo)
            .arg("--out")
            .arg(&graph)
            .output()
            .expect("eg should run");
        succeeded(&scan, "eg scan");
        let id = place["record_id"].as_str().expect("record id");
        assert!(
            fs::read_to_string(&graph)
                .expect("graph")
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|record| record["id"] == id && record["name"] == place["name"]),
            "{branch}: {id}"
        );
        self.git(&["checkout", "-q", "main"]);
    }

    /// Whether the library of a tree builds, in a folder of its own.
    fn builds(&self, tree: &str) -> bool {
        let out = self
            .temp
            .path()
            .join(format!("out-{}", tree.replace('/', "-")));
        fs::create_dir_all(&out).expect("out dir");
        let archive = out.join("tree.tar");
        self.git(&["archive", "-o", archive.to_str().expect("utf-8"), tree]);
        let untar = Command::new("tar")
            .arg("-xf")
            .arg(&archive)
            .arg("-C")
            .arg(&out)
            .output()
            .expect("tar should run");
        succeeded(&untar, "tar");
        rustc(&out)
    }
}

type Edit<'a> = (&'a str, &'a str, &'a str);

fn rustc(dir: &Path) -> bool {
    Command::new("rustc")
        .args(["--edition=2021", "--crate-type=lib", "--emit=metadata"])
        .args(["--cap-lints=allow", "-o"])
        .arg(dir.join("lib.rmeta"))
        .arg(dir.join("src/lib.rs"))
        .output()
        .expect("rustc should run")
        .status
        .success()
}

fn rows(listed: &Value) -> Vec<Value> {
    let rows = listed["rows"].as_array().expect("rows").clone();
    assert_eq!(listed["total"], rows.len());
    rows
}

/// `code: detail` of each row.
fn told(rows: &[Value]) -> Vec<String> {
    rows.iter()
        .map(|row| {
            format!(
                "{}: {}",
                row["code"].as_str().expect("code"),
                row["detail"].as_str().expect("detail")
            )
        })
        .collect()
}

struct Case {
    name: &'static str,
    left: &'static [Edit<'static>],
    right: &'static [Edit<'static>],
    /// The code and detail of the one row, what changed, and the places that
    /// count on it. Nothing when the merge is fine.
    told: Option<[&'static str; 3]>,
}

/// The shop with a field more, and with its one literal of the item.
const SIZE: &[Edit<'static>] = &[
    (
        "src/shop.rs",
        "    pub price: u32,\n",
        "    pub price: u32,\n    pub size: u8,\n",
    ),
    ("src/shop.rs", "price: 1, name", "price: 1, size: 0, name"),
];
const TITLE: &[Edit<'static>] = &[
    (
        "src/shop.rs",
        "    pub name: String,\n",
        "    pub title: String,\n",
    ),
    ("src/shop.rs", "price: 1, name", "price: 1, title: name"),
];

const CASES: &[Case] = &[
    Case {
        name: "a new field and two new literals in one function",
        left: SIZE,
        right: &[(
            "src/till.rs",
            "",
            "\npub fn free(name: String) -> [Item; 2] {\n    let one = Item { price: 0, name };\n    let name = String::new();\n    [one, Item { price: 0, name }]\n}\n",
        )],
        told: Some([
            "fields_changed: `Item { .. }` does not name `size`",
            "left src/shop.rs:2",
            "right src/till.rs:8, right src/till.rs:10",
        ]),
    },
    Case {
        name: "a new field and a new pattern",
        left: SIZE,
        right: &[(
            "src/till.rs",
            "",
            "\npub fn split(item: Item) -> (u32, String) {\n    let Item { price, name } = item;\n    (price, name)\n}\n",
        )],
        told: Some([
            "fields_changed: `Item { .. }` does not name `size`",
            "left src/shop.rs:2",
            "right src/till.rs:8",
        ]),
    },
    Case {
        name: "a renamed field and a new literal",
        left: TITLE,
        right: &[(
            "src/till.rs",
            "",
            "\npub fn free(name: String) -> Item {\n    Item { price: 0, name }\n}\n",
        )],
        told: Some([
            "fields_changed: `Item { .. }` does not name `title` and names `name`, which is not there",
            "left src/shop.rs:2",
            "right src/till.rs:8",
        ]),
    },
    Case {
        name: "a renamed field and a new read",
        left: TITLE,
        right: &[(
            "src/till.rs",
            "",
            "\npub fn label(item: &Item) -> &str {\n    &item.name\n}\n",
        )],
        told: Some([
            "name_gone: no field `name` is left",
            "right src/shop.rs:2",
            "right src/till.rs:8",
        ]),
    },
    Case {
        name: "named fields and a new call with arguments",
        left: &[(
            "src/shop.rs",
            "pub struct Pair(pub u8, pub u8);",
            "pub struct Pair {\n    pub a: u8,\n    pub b: u8,\n}",
        )],
        right: &[(
            "src/till.rs",
            "",
            "\npub fn pair() -> crate::shop::Pair {\n    crate::shop::Pair(1, 2)\n}\n",
        )],
        told: Some([
            "fields_changed: `Pair(..)` is not how its fields are written",
            "left src/shop.rs:21",
            "right src/till.rs:8",
        ]),
    },
    Case {
        name: "a new parameter and a new call",
        left: &[(
            "src/shop.rs",
            "total(items: &[Item])",
            "total(items: &[Item], _tax: u32)",
        )],
        right: &[(
            "src/till.rs",
            "",
            "\npub fn sum(items: &[Item]) -> u32 {\n    crate::shop::total(items)\n}\n",
        )],
        told: Some([
            "arguments_changed: `total` gets 1 argument and takes 2",
            "left src/shop.rs:33",
            "right src/till.rs:8",
        ]),
    },
    Case {
        name: "a new parameter and a new method call in a macro",
        left: &[(
            "src/shop.rs",
            "taxed(&self, rate: u32)",
            "taxed(&self, rate: u32, _round: bool)",
        )],
        right: &[(
            "src/till.rs",
            "",
            "\npub fn check(item: &Item) {\n    assert_eq!(\n        item.taxed(2),\n        2\n    );\n}\n",
        )],
        told: Some([
            "arguments_changed: `taxed` gets 1 argument and takes 2",
            "left src/shop.rs:28",
            "right src/till.rs:9",
        ]),
    },
    Case {
        name: "a wider variant and a new pattern",
        left: &[("src/shop.rs", "Card(u32)", "Card(u32, u8)")],
        right: &[(
            "src/till.rs",
            "",
            "\npub fn fee(by: &crate::shop::Payment) -> bool {\n    if let crate::shop::Payment::Card(fee) = by { *fee > 0 } else { false }\n}\n",
        )],
        told: Some([
            "arguments_changed: `Card` gets 1 argument and takes 2",
            "left src/shop.rs:9",
            "right src/till.rs:8",
        ]),
    },
    Case {
        name: "a renamed function and a new call",
        left: &[("src/shop.rs", "pub fn total(", "pub fn sum_of(")],
        right: &[(
            "src/till.rs",
            "",
            "\npub fn sum(items: &[Item]) -> u32 {\n    crate::shop::total(items)\n}\n",
        )],
        told: Some([
            "name_gone: nothing named `total` is left",
            "right src/shop.rs:33",
            "right src/till.rs:8",
        ]),
    },
    Case {
        name: "a renamed constructor and a new call, with one of its name elsewhere",
        left: &[("src/shop.rs", "pub fn named(", "pub fn called(")],
        right: &[(
            "src/till.rs",
            "",
            "\npub fn book(name: String) -> Item {\n    Item::named(name)\n}\n",
        )],
        told: Some([
            "name_gone: nothing named `Item::named` is left",
            "right src/shop.rs:24",
            "right src/till.rs:8",
        ]),
    },
    Case {
        name: "a renamed method and a new call",
        left: &[("src/shop.rs", "pub fn taxed(", "pub fn with_tax(")],
        right: &[(
            "src/till.rs",
            "",
            "\npub fn tax(item: &Item) -> u32 {\n    item.taxed(2)\n}\n",
        )],
        told: Some([
            "name_gone: no method `taxed` is left",
            "right src/shop.rs:28",
            "right src/till.rs:8",
        ]),
    },
    Case {
        name: "a renamed macro and a new call",
        left: &[("src/lib.rs", "macro_rules! loud", "macro_rules! louder")],
        right: &[(
            "src/till.rs",
            "",
            "\npub fn one() -> u32 {\n    loud!(1)\n}\n",
        )],
        told: Some([
            "name_gone: no macro `loud!` is left",
            "right src/lib.rs:1",
            "right src/till.rs:8",
        ]),
    },
    Case {
        name: "a moved function and a new import",
        left: &[
            (
                "src/shop.rs",
                "pub fn total(items: &[Item]) -> u32 {\n    items.iter().map(|item| item.price).sum()\n}\n",
                "",
            ),
            (
                "src/sums.rs",
                "",
                "use crate::shop::Item;\npub fn total(items: &[Item]) -> u32 {\n    items.iter().map(|item| item.price).sum()\n}\n",
            ),
            (
                "src/lib.rs",
                "pub mod shop;\n",
                "pub mod shop;\npub mod sums;\n",
            ),
        ],
        right: &[(
            "src/till.rs",
            "",
            "\npub fn sum(items: &[Item]) -> u32 {\n    use crate::shop::total;\n    total(items)\n}\n",
        )],
        told: Some([
            "path_gone: nothing is at `crate::shop::total`",
            "right src/shop.rs:33",
            "right src/till.rs:8",
        ]),
    },
    Case {
        name: "a new variant and a new match",
        left: &[("src/shop.rs", "    Cash,\n", "    Cash,\n    Voucher,\n")],
        right: &[(
            "src/till.rs",
            "",
            "\npub fn fee(by: &crate::shop::Payment) -> u32 {\n    use crate::shop::Payment as P;\n    match by {\n        P::Cash => 0,\n        P::Card(fee) => *fee,\n    }\n}\n",
        )],
        told: Some([
            "variant_not_matched: a `match` on `Payment` has no arm for `Voucher`",
            "left src/shop.rs:9",
            "right src/till.rs:9",
        ]),
    },
    Case {
        name: "a new trait method and a new impl",
        left: &[(
            "src/shop.rs",
            "    fn print(&self) -> String;\n",
            "    fn print(&self) -> String;\n    fn cut(&self);\n",
        )],
        right: &[(
            "src/till.rs",
            "",
            "\npub struct Ink;\nimpl crate::shop::Printer for Ink {\n    fn print(&self) -> String {\n        String::new()\n    }\n}\n",
        )],
        told: Some([
            "trait_items_changed: `impl Printer for Ink` lacks `cut`",
            "left src/shop.rs:14",
            "right src/till.rs:8",
        ]),
    },
    Case {
        name: "a trait method that leaves and a new impl",
        left: &[("src/shop.rs", "    fn zero(&self);\n", "")],
        right: &[(
            "src/till.rs",
            "",
            "\npub struct Ink;\nimpl crate::shop::Scale for Ink {\n    fn weigh(&self) -> u32 {\n        1\n    }\n    fn zero(&self) {}\n}\n",
        )],
        told: Some([
            "trait_items_changed: `impl Scale for Ink` has `zero`, which the trait has not",
            "left src/shop.rs:16",
            "right src/till.rs:8",
        ]),
    },
    Case {
        name: "one helper written twice",
        left: &[(
            "src/shop.rs",
            "pub enum Payment",
            "fn half(n: u32) -> u32 {\n    n / 2\n}\n\npub enum Payment",
        )],
        right: &[(
            "src/shop.rs",
            "pub const LIMIT",
            "fn half(n: u32) -> u32 {\n    n / 2\n}\n\npub const LIMIT",
        )],
        told: Some([
            "declared_twice: both declare `half` in the same place",
            "left src/shop.rs:7",
            "right src/shop.rs:37",
        ]),
    },
    Case {
        name: "two new entries and one new length",
        left: &[
            ("src/shop.rs", "[&str; 3]", "[&str; 4]"),
            (
                "src/shop.rs",
                "    \"red\",\n",
                "    \"red\",\n    \"green\",\n",
            ),
        ],
        right: &[
            ("src/shop.rs", "[&str; 3]", "[&str; 4]"),
            (
                "src/shop.rs",
                "    \"white\",\n",
                "    \"white\",\n    \"black\",\n",
            ),
        ],
        told: Some([
            "length_changed: `COLOURS` says 4 and lists 5",
            "left src/shop.rs:39",
            "right src/shop.rs:39",
        ]),
    },
    Case {
        name: "a new field and a literal that takes the rest from elsewhere",
        left: SIZE,
        right: &[(
            "src/till.rs",
            "",
            "\npub fn free(item: Item) -> Item {\n    Item { price: 0, ..item }\n}\n",
        )],
        told: None,
    },
    Case {
        name: "a new variant and a match with an arm for the rest",
        left: &[("src/shop.rs", "    Cash,\n", "    Cash,\n    Voucher,\n")],
        right: &[(
            "src/till.rs",
            "",
            "\npub fn fee(by: &crate::shop::Payment) -> u32 {\n    match by {\n        crate::shop::Payment::Card(fee) => *fee,\n        _ => 0,\n    }\n}\n",
        )],
        told: None,
    },
    Case {
        name: "a new parameter and a closure of the same name",
        left: &[(
            "src/shop.rs",
            "total(items: &[Item])",
            "total(items: &[Item], _tax: u32)",
        )],
        right: &[(
            "src/till.rs",
            "",
            "\npub fn twice() -> u32 {\n    let total = |n: u32| n * 2;\n    total(1)\n}\n",
        )],
        told: None,
    },
    Case {
        name: "a new trait method with a body and a new impl",
        left: &[(
            "src/shop.rs",
            "    fn print(&self) -> String;\n",
            "    fn print(&self) -> String;\n    fn cut(&self) {}\n",
        )],
        right: &[(
            "src/till.rs",
            "",
            "\npub struct Ink;\nimpl crate::shop::Printer for Ink {\n    fn print(&self) -> String {\n        String::new()\n    }\n}\n",
        )],
        told: None,
    },
    Case {
        name: "a helper in two modules, and one in an impl",
        left: &[(
            "src/shop.rs",
            "",
            "\nfn half(n: u32) -> u32 {\n    n / 2\n}\n",
        )],
        right: &[
            (
                "src/till.rs",
                "",
                "\nfn half(n: u32) -> u32 {\n    n / 2\n}\n",
            ),
            (
                "src/shop.rs",
                "    pub fn named(",
                "    pub fn half(&self) {}\n    pub fn named(",
            ),
        ],
        told: None,
    },
    Case {
        name: "a function that leaves and a method of the standard library",
        left: &[(
            "src/shop.rs",
            "pub fn taxed(&self, rate: u32)",
            "pub fn with_tax(&self, rate: u32)",
        )],
        right: &[(
            "src/till.rs",
            "",
            "\npub fn last(items: &[Item]) -> Option<&Item> {\n    items.last()\n}\n",
        )],
        told: None,
    },
];

/// What changed, and the places, as `revision path:line`.
fn cited(row: &Value) -> [String; 2] {
    let place = |place: &Value| {
        format!(
            "{} {}:{}",
            place["revision"].as_str().expect("revision"),
            place["path"].as_str().expect("path"),
            place["line"]
        )
    };
    let places: Vec<String> = rows(&row["places"]).iter().map(place).collect();
    [place(&row["changed"]), places.join(", ")]
}

fn check(case: &Case) {
    let fixture = Fixture::new(&[]);
    fixture.branch("left", case.left);
    fixture.branch("right", case.right);
    // Each side builds alone. Git merges them without a conflict.
    assert!(fixture.builds("left"), "{}: left", case.name);
    assert!(fixture.builds("right"), "{}: right", case.name);
    let merged = fixture.git(&["merge-tree", "--write-tree", "left", "right"]);
    assert_eq!(
        fixture.builds(merged.trim()),
        case.told.is_none(),
        "{}: merged",
        case.name
    );

    let found = fixture.breaks();
    let expected: Vec<&str> = case.told.iter().map(|[what, ..]| *what).collect();
    assert_eq!(told(&found), expected, "{}", case.name);
    let Some([what, changed, places]) = case.told else {
        return;
    };
    assert_eq!(cited(&found[0]), [changed, places], "{}", case.name);

    // The order of the two makes no difference, but where both sides did the same.
    let turned = fixture.answer(&["right", "left"]);
    let turned = rows(&turned["pairs"][0]["breaks"]);
    assert_eq!(told(&turned), expected, "{}, turned", case.name);
    let both_did = ["declared_twice", "length_changed"];
    let order = if both_did.iter().any(|code| what.starts_with(code)) {
        [places, changed]
    } else {
        [changed, places]
    };
    assert_eq!(cited(&turned[0]), order, "{}, turned", case.name);
}

#[test]
fn each_break_of_a_merge_is_told_and_rustc_agrees() {
    // Each case runs Git and rustc many times.
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some(case) =
                    CASES.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                {
                    check(case);
                }
            });
        }
    });
}

/// A repository with one break: a new field on `left`, new literals on `right`.
fn one_break() -> Fixture {
    let fixture = Fixture::new(&[]);
    fixture.branch("left", SIZE);
    fixture.branch(
        "right",
        &[(
            "src/till.rs",
            "",
            "\npub fn free(name: String) -> Item {\n    Item { price: 0, name }\n}\n\npub fn dear(name: String) -> Item {\n    Item { price: 99, name }\n}\n",
        )],
    );
    fixture
}

#[test]
fn a_row_cites_both_sides() {
    let fixture = one_break();
    let answer = fixture.answer(&["left", "right"]);
    let pair = &answer["pairs"][0];
    assert_eq!(pair["left"], "left");
    assert_eq!(pair["right"], "right");
    assert_eq!(
        pair["merge_base"],
        fixture.git(&["rev-parse", "main"]).trim()
    );
    assert_eq!(pair["relation"], "diverged");
    assert_eq!(pair["conflicts"]["total"], 0);
    let row = &rows(&pair["breaks"])[0];

    let changed = &row["changed"];
    assert_eq!(changed["revision"], "left");
    assert_eq!(changed["path"], "src/shop.rs");
    assert_eq!(changed["line"], 2);
    assert_eq!(changed["name"], "shop::Item");

    let places = rows(&row["places"]);
    let brief: Vec<_> = places
        .iter()
        .map(|place| {
            (
                place["revision"].as_str().expect("revision"),
                place["path"].as_str().expect("path"),
                place["line"].as_u64().expect("line"),
                place["name"].as_str().expect("name"),
            )
        })
        .collect();
    assert_eq!(
        brief,
        [
            ("right", "src/till.rs", 8, "till::free"),
            ("right", "src/till.rs", 12, "till::dear"),
        ]
    );

    fixture.scans_to("left", changed);
    fixture.scans_to("right", &places[0]);
}

#[test]
fn the_item_that_changed_is_cited_and_not_another_of_its_name() {
    let fixture = Fixture::new(&[("src/about.rs", "pub fn total() {}\npub fn left() {}\n")]);
    fixture.branch(
        "left",
        &[(
            "src/shop.rs",
            "pub fn total(items: &[Item])",
            "pub fn total(items: &[Item], _more: u32)",
        )],
    );
    fixture.branch(
        "right",
        &[(
            "src/till.rs",
            "",
            "\npub fn sum(items: &[Item]) -> u32 {\n    crate::shop::total(items)\n}\n",
        )],
    );
    let breaks = fixture.breaks();
    assert_eq!(breaks.len(), 1);
    assert_eq!(breaks[0]["code"], "arguments_changed");
    assert_eq!(breaks[0]["changed"]["path"], "src/shop.rs");
    assert_eq!(breaks[0]["changed"]["revision"], "left");
}

const KINDS: &str = "\
pub enum Kind {
    A,
}
pub enum Sort {
    A,
}
pub trait Able {
    fn a(&self);
}
pub trait Near {
    fn a(&self);
}
pub struct One;
pub struct Two;
impl One {
    pub fn call(_n: u8) {}
}
impl Two {
    pub fn call(_n: u8) {}
}
pub mod deep {
    pub fn stays() {}
    pub fn alone(_n: u8) {}
    pub fn moves() {}
}
pub mod high {}
pub fn twin() {}
impl One {
}
impl Two {
}
// The end.
";

/// Each break stands next to code that looks nearly like it.
const NEAR: &str = "\
use crate::kinds::*;
pub struct X;
pub struct Y;
impl Near for X {
    fn a(&self) {}
}
impl Able for X {
    fn a(&self) {}
}
impl Able for Y {
    fn a(&self) {}
}
pub fn first(sort: &Sort, kind: &Kind) {
    use crate::kinds::deep::stays;
    use crate::kinds::deep::moves;
    match sort {
        Sort::A => stays(),
    }
    match kind {
        Kind::A => moves(),
    }
    One::call(1);
    Two::call(1);
    crate::kinds::deep::alone(1);
}
pub fn second(kind: &Kind) {
    use crate::kinds::deep::moves as go;
    One::call(1);
    Two::call(1);
    match kind {
        Kind::A => go(),
    }
}
";

/// A change of each kind, and other line numbers than in the merge.
const NEAR_LEFT: &[Edit<'static>] = &[
    ("src/near.rs", "// One.\n", "// One.\n// More.\n"),
    ("src/kinds.rs", "alone(_n: u8)", "alone(_n: u8, _m: u8)"),
    (
        "src/kinds.rs",
        "pub enum Kind {\n",
        "pub enum Kind {\n    B,\n",
    ),
    (
        "src/kinds.rs",
        "pub trait Able {\n",
        "pub trait Able {\n    fn b(&self);\n",
    ),
    (
        "src/kinds.rs",
        "impl Two {\n    pub fn call(_n: u8)",
        "impl Two {\n    pub fn call(_n: u8, _m: u8)",
    ),
    ("src/kinds.rs", "    pub fn moves() {}\n", ""),
    (
        "src/kinds.rs",
        "pub mod high {}",
        "pub mod high {\n    pub fn moves() {}\n}",
    ),
    (
        "src/kinds.rs",
        "impl Two {\n}",
        "impl Two {\n    pub fn twin() {}\n}",
    ),
];

#[test]
fn a_place_is_the_one_that_breaks_and_not_one_like_it() {
    let lib = format!("{LIB}pub mod kinds;\npub mod near;\n");
    let fixture = Fixture::new(&[
        ("src/lib.rs", &lib),
        ("src/kinds.rs", KINDS),
        // The merge has other line numbers than either side.
        ("src/near.rs", "// One.\n// Two.\n// Three.\n"),
    ]);
    fixture.branch("left", NEAR_LEFT);
    fixture.branch(
        "right",
        &[
            ("src/near.rs", "", NEAR),
            (
                "src/kinds.rs",
                "// The end.\n",
                "// The end.\n// It is.\nimpl Two {\n    pub fn twin() {}\n}\n",
            ),
        ],
    );
    assert!(fixture.builds("left"));
    assert!(fixture.builds("right"));
    let at = |place: &Value| {
        format!(
            "{}:{}",
            place["path"].as_str().unwrap_or("?"),
            place["line"]
        )
    };
    let told: Vec<(String, String, Vec<String>)> = fixture
        .breaks()
        .iter()
        .map(|row| {
            (
                row["detail"].as_str().unwrap_or("?").to_owned(),
                at(&row["changed"]),
                rows(&row["places"]).iter().map(at).collect(),
            )
        })
        .collect();
    let row = |detail: &str, changed: &str, places: &[&str]| {
        (
            detail.to_owned(),
            format!("src/kinds.rs:{changed}"),
            places.iter().map(|one| (*one).to_owned()).collect(),
        )
    };
    assert_eq!(
        told,
        [
            row(
                "`alone` gets 1 argument and takes 2",
                "25",
                &["src/near.rs:27"]
            ),
            row(
                "`call` gets 1 argument and takes 2",
                "21",
                &["src/near.rs:26", "src/near.rs:32"]
            ),
            row(
                "both declare `twin` in the same place",
                "34",
                &["src/kinds.rs:35"]
            ),
            row(
                "nothing is at `crate::kinds::deep::moves`",
                "24",
                &["src/near.rs:18", "src/near.rs:30"]
            ),
            row("`impl Able for X` lacks `b`", "9", &["src/near.rs:10"]),
            row("`impl Able for Y` lacks `b`", "9", &["src/near.rs:13"]),
            row(
                "a `match` on `Kind` has no arm for `B`",
                "2",
                &["src/near.rs:22", "src/near.rs:33"]
            ),
        ]
    );
}

#[test]
fn a_place_in_a_file_that_the_other_side_renamed_is_cited_where_it_was() {
    let fixture = Fixture::new(&[]);
    // `left` changes the callee and renames the file that `right` adds calls to.
    fixture.git(&["checkout", "-q", "-b", "left", "main"]);
    fixture.git(&["mv", "src/till.rs", "src/desk.rs"]);
    fixture.write("src/lib.rs", &LIB.replace("pub mod till;", "pub mod desk;"));
    fixture.write(
        "src/shop.rs",
        &SHOP.replace(
            "pub fn total(items: &[Item])",
            "pub fn total(items: &[Item], _more: u32)",
        ),
    );
    fixture.commit("left");
    fixture.git(&["checkout", "-q", "main"]);
    let calls = "\npub fn sum(items: &[Item]) -> u32 {\n    crate::shop::total(items)\n}\n";
    fixture.branch("right", &[("src/till.rs", "", calls)]);

    for revisions in [["left", "right"], ["right", "left"]] {
        let answer = fixture.answer(&revisions);
        let breaks = rows(&answer["pairs"][0]["breaks"]);
        assert_eq!(breaks.len(), 1, "{breaks:#?}");
        let place = &breaks[0]["places"]["rows"][0];
        assert_eq!(place["revision"], "right");
        assert_eq!(place["path"], "src/till.rs");
        assert_eq!(place["line"], 8);
        assert_eq!(place["name"], "till::sum");
        fixture.scans_to("right", place);
    }
}

#[test]
fn of_two_arrays_with_one_name_the_one_that_breaks_is_cited() {
    let list = |name: &str, size: u8, entries: &str| {
        format!("pub mod {name} {{\n    pub const ITEMS: [u8; {size}] = [\n{entries}    ];\n}}\n")
    };
    let other = list("b", 1, "        9,\n");
    let text = |size, entries: &str| list("a", size, entries) + &other;
    let old = text(4, "        1,\n        2,\n        3,\n        4,\n");
    let fixture = Fixture::new(&[("src/lists.rs", &old)]);
    for (branch, entries) in [
        (
            "left",
            "        1,\n        2,\n        0,\n        3,\n        4,\n",
        ),
        (
            "right",
            "        1,\n        2,\n        3,\n        4,\n        5,\n",
        ),
    ] {
        fixture.git(&["checkout", "-q", "-b", branch, "main"]);
        fixture.write("src/lists.rs", &text(5, entries));
        fixture.commit(branch);
    }
    let breaks = fixture.breaks();
    assert_eq!(breaks.len(), 1, "{breaks:#?}");
    assert_eq!(breaks[0]["detail"], "`ITEMS` says 5 and lists 6");
    assert_eq!(breaks[0]["changed"]["line"], 2);
    assert_eq!(breaks[0]["places"]["rows"][0]["line"], 2);
}

#[test]
fn of_two_uses_that_look_alike_the_one_that_breaks_is_cited() {
    let items = "\
pub mod a {
    pub fn f() {}
}
pub mod b {
    pub fn f() {}
}
pub mod c {}
pub struct One;
pub trait Able<T> {
    fn work(&self, _t: T) {}
    fn rest(&self) {}
}
";
    let lib = format!("{LIB}pub mod items;\npub mod uses;\n");
    let fixture = Fixture::new(&[
        ("src/lib.rs", &lib),
        ("src/items.rs", items),
        ("src/uses.rs", "pub mod twin {}\n// One.\n// Two.\n"),
    ]);
    fixture.branch(
        "left",
        &[
            ("src/items.rs", "    pub fn f() {}\n", ""),
            (
                "src/items.rs",
                "pub mod c {}",
                "pub mod c {\n    pub fn f() {}\n}",
            ),
            ("src/items.rs", "    fn rest(&self) {}\n", ""),
            (
                "src/uses.rs",
                "pub mod twin {}\n",
                "pub fn twin() {}\npub mod twin {}\n",
            ),
        ],
    );
    let uses = "\
use crate::items::{One, Able};
pub fn first() {
    use crate::items::b::f as good;
    use crate::items::a::f as bad;
    good();
    bad();
}
impl Able<u8> for One {
    fn work(&self, _t: u8) {}
}
impl Able<u16> for One {
    fn rest(&self) {}
}
pub fn twin() {}
";
    fixture.branch("right", &[("src/uses.rs", "", uses)]);
    assert!(fixture.builds("left"));
    assert!(fixture.builds("right"));
    let found: Vec<(String, u64, u64)> = fixture
        .breaks()
        .iter()
        .map(|row| {
            let line = |place: &Value| place["line"].as_u64().unwrap_or(0);
            (
                row["code"].as_str().unwrap_or("?").to_owned(),
                line(&row["changed"]),
                line(&row["places"]["rows"][0]),
            )
        })
        .collect();
    let row = |code: &str, changed, place| (code.to_owned(), changed, place);
    assert_eq!(
        found,
        [
            row("declared_twice", 1, 17),
            row("path_gone", 2, 7),
            row("trait_items_changed", 10, 14),
        ]
    );
}

#[test]
fn a_number_that_both_sides_take_is_told_although_it_builds() {
    let fixture = Fixture::new(&[
        ("docs/adr/0001-start.md", "# Start\n"),
        ("docs/adr/0002-next.md", "# Next\n"),
        ("docs/plans/2026-01-01-a.md", "a\n"),
        ("docs/plans/2026-01-02-b.md", "b\n"),
    ]);
    let bump = ("src/shop.rs", "LIMIT: u32 = 10;", "LIMIT: u32 = 11;");
    fixture.branch(
        "left",
        &[
            bump,
            ("src/shop.rs", "pub enum", "pub struct Left;\n\npub enum"),
            ("docs/adr/0003-left.md", "", "# Left\n"),
            ("docs/plans/2026-01-03-c.md", "", "c\n"),
        ],
    );
    fixture.branch(
        "right",
        &[
            bump,
            ("docs/adr/0003-right.md", "", "# Right\n"),
            ("docs/plans/2026-01-04-d.md", "", "d\n"),
        ],
    );
    assert_eq!(
        told(&fixture.breaks()),
        [
            "number_taken: both add number 0003 to `docs/adr`",
            "same_value: both change `LIMIT` from 10 to 11",
        ]
    );

    // The same change on both sides is one change, not two.
    fixture.git(&["checkout", "-q", "-b", "picked", "main"]);
    fixture.write("src/shop.rs", &SHOP.replace("= 10;", "= 11;"));
    fixture.commit("picked");
    let answer = fixture.answer(&["picked", "right"]);
    assert_eq!(answer["pairs"][0]["breaks"]["total"], 0);
}

#[test]
fn every_pair_is_compared_and_a_branch_behind_another_is_no_pair() {
    let fixture = one_break();
    fixture.git(&["checkout", "-q", "-b", "later", "left"]);
    fixture.write("notes.md", "later\n");
    fixture.commit("later");
    let answer = fixture.answer(&["main", "left", "right", "later"]);
    let pairs: Vec<_> = answer["pairs"]
        .as_array()
        .expect("pairs")
        .iter()
        .map(|pair| {
            (
                pair["left"].as_str().expect("left"),
                pair["right"].as_str().expect("right"),
                pair["relation"].as_str().expect("relation"),
                pair["breaks"]["total"].as_u64().expect("total"),
            )
        })
        .collect();
    assert_eq!(
        pairs,
        [
            ("main", "left", "contained", 0),
            ("main", "right", "contained", 0),
            ("main", "later", "contained", 0),
            ("left", "right", "diverged", 1),
            ("left", "later", "contained", 0),
            ("right", "later", "diverged", 1),
        ]
    );
}

#[test]
fn a_conflict_is_named_and_its_file_is_not_judged() {
    let fixture = Fixture::new(&[]);
    fixture.branch(
        "left",
        &[
            (
                "src/shop.rs",
                "total(items: &[Item])",
                "total(items: &[Item], _tax: u32)",
            ),
            ("src/till.rs", "items.first()", "items.iter().next()"),
        ],
    );
    fixture.branch(
        "right",
        &[
            ("src/till.rs", "items.first()", "items.get(0)"),
            (
                "src/till.rs",
                "",
                "\npub fn sum(items: &[Item]) -> u32 {\n    crate::shop::total(items)\n}\n",
            ),
            (
                "src/lib.rs",
                "",
                "\npub fn sum(items: &[shop::Item]) -> u32 {\n    shop::total(items)\n}\n",
            ),
        ],
    );
    let answer = fixture.answer(&["left", "right"]);
    let pair = &answer["pairs"][0];
    assert_eq!(
        pair["conflicts"]["rows"],
        serde_json::json!(["src/till.rs"])
    );
    let breaks = rows(&pair["breaks"]);
    assert_eq!(
        told(&breaks),
        ["arguments_changed: `total` gets 1 argument and takes 2"]
    );
    let places = rows(&breaks[0]["places"]);
    assert_eq!(places.len(), 1);
    assert_eq!(places[0]["path"], "src/lib.rs");
}

#[test]
fn a_file_that_was_not_read_is_named() {
    let fixture = Fixture::new(&[
        ("tools/run.py", "print(1)\n"),
        // Neither side changes this one.
        ("src/old.rs", "pub fn f( {\n"),
    ]);
    fixture.branch("left", &[("src/broken.rs", "", "pub fn f( {\n")]);
    fixture.branch(
        "right",
        &[("tools/run.py", "1", "2"), ("notes.md", "", "x\n")],
    );
    let answer = fixture.answer(&["left", "right"]);
    assert_eq!(
        answer["pairs"][0]["not_read"]["rows"],
        serde_json::json!([
            { "path": "src/broken.rs", "reason": "parsed_in_part" },
            { "path": "tools/run.py", "reason": "language_not_supported" },
        ])
    );
}

#[test]
fn files_that_the_settings_leave_out_count_for_nothing() {
    let used = "pub fn used() {\n    gone();\n}\n";
    let fixture = Fixture::new(&[
        ("egregore.toml", "[scan]\nexclude = [\"corpus/**\"]\n"),
        ("corpus/a.rs", "pub fn gone() {}\n"),
        ("corpus/run.py", "print(1)\n"),
        ("corpus/0001-a.md", "a\n"),
        ("src/[odd]{1}.rs", "pub fn left() {}\npub fn lost() {}\n"),
        ("crates/one/Cargo.toml", &MANIFEST.replace("demo", "one")),
        ("crates/one/src/lib.rs", "pub fn first() {}\n"),
    ]);
    fixture.branch(
        "left",
        &[
            ("corpus/a.rs", "pub fn gone() {}\n", ""),
            ("corpus/run.py", "1", "2"),
            ("corpus/broken.rs", "", "fn f( {\n"),
            ("corpus/0002-b.md", "", "b\n"),
            ("src/[odd]{1}.rs", "pub fn lost() {}\n", ""),
        ],
    );
    fixture.branch(
        "right",
        &[
            ("corpus/b.rs", "", used),
            ("corpus/0002-c.md", "", "c\n"),
            (
                "crates/one/src/lib.rs",
                "",
                "pub fn before() {}\npub fn calls() {\n    lost();\n}\npub fn after() {}\n",
            ),
        ],
    );
    // The settings are those of the folder that the command runs in.
    let output = Command::new(env!("CARGO_BIN_EXE_eg"))
        .args(["collide", "left", "right", "--format", "json"])
        .current_dir(&fixture.repo)
        .output()
        .expect("eg should run");
    let answer: Value =
        serde_json::from_str(&succeeded(&output, "eg collide")).expect("one JSON answer");
    let answer = &answer["result"];
    let pair = &answer["pairs"][0];
    assert_eq!(pair["not_read"]["total"], 0, "{pair:#}");
    let breaks = rows(&pair["breaks"]);
    assert_eq!(breaks.len(), 1, "{breaks:#?}");
    let changed = &breaks[0]["changed"];
    assert_eq!(changed["path"], "src/[odd]{1}.rs");
    let place = &breaks[0]["places"]["rows"][0];
    assert_eq!(place["path"], "crates/one/src/lib.rs");
    assert!(
        place["name"]
            .as_str()
            .is_some_and(|name| name.ends_with("calls"))
    );
    // The left side has lost it, so the right one is cited for both.
    assert_eq!(changed["revision"], "right");
    fixture.scans_to("right", changed);
    fixture.scans_to("right", place);
}

#[cfg(unix)]
#[test]
fn a_shallow_clone_with_links_reads_like_the_whole() {
    let fixture = one_break();
    fixture.git(&["checkout", "-q", "right"]);
    std::os::unix::fs::symlink("till.rs", fixture.repo.join("src/link.rs")).expect("link");
    fixture.commit("link");
    let clone = fixture.temp.path().join("clone");
    let output = aletheia_egregore::git_command::git()
        .args(["clone", "-q", "--depth=3", "--no-single-branch"])
        .arg(format!("file://{}", fixture.repo.display()))
        .arg(&clone)
        // The helper allows no transport. This one reads the folder above.
        .env("GIT_ALLOW_PROTOCOL", "file")
        .output()
        .expect("git should run");
    succeeded(&output, "git clone");
    let output = Command::new(env!("CARGO_BIN_EXE_eg"))
        .args(["collide", "origin/left", "origin/right", "--format", "json"])
        .current_dir(&clone)
        .output()
        .expect("eg should run");
    let text = succeeded(&output, "eg collide");
    let answer: Value = serde_json::from_str(&text).expect("json");
    let pair = &answer["result"]["pairs"][0];
    assert_eq!(pair["breaks"]["total"], 1);
    // The text of a link is a path, not Rust.
    assert_eq!(pair["not_read"]["total"], 0);
}

#[test]
fn the_repository_is_left_as_it_was_and_its_programs_do_not_run() {
    let fixture = one_break();
    let marker = fixture.temp.path().join("ran");
    fixture.git(&[
        "config",
        "merge.trap.driver",
        &format!("touch {}", marker.display()),
    ]);
    fixture.write(".git/info/attributes", "* merge=trap\n");
    fixture.branch(
        "other",
        &[("src/shop.rs", "pub enum", "pub struct Other;\n\npub enum")],
    );
    fixture.write("src/till.rs", "not committed\n");
    let state = || {
        (
            fixture.git(&["status", "--porcelain"]),
            fixture.git(&["count-objects", "-v"]),
            fixture.git(&["for-each-ref"]),
        )
    };
    let before = state();
    let first = fixture.eg(&["left", "right", "other", "--format", "json"]);
    let second = fixture.eg(&["left", "right", "other", "--format", "json"]);
    succeeded(&first, "eg collide");
    assert_eq!(first.stdout, second.stdout);
    assert_eq!(state(), before);
    assert!(!marker.exists(), "a merge driver ran");
}

#[test]
fn text_names_the_pair_the_break_and_the_places() {
    let fixture = one_break();
    let text = succeeded(&fixture.eg(&["left", "right"]), "eg collide");
    for part in [
        "left + right: 1 break, 0 conflicts",
        "fields_changed: `Item { .. }` does not name `size`",
        "changed: src/shop.rs:2 shop::Item (left)",
        "src/till.rs:8 till::free (right)",
        "src/till.rs:12 till::dear (right)",
    ] {
        assert!(text.contains(part), "no {part:?} in\n{text}");
    }
    assert!(!text.contains(" more"), "nothing is left out:\n{text}");
    let text = succeeded(&fixture.eg(&["main", "left"]), "eg collide");
    assert!(text.starts_with("main + left: nothing to merge, one contains the other\n"));
}

#[test]
fn long_lists_are_cut_and_say_so() {
    let count = 21;
    let files = |text: &str| -> Vec<(String, String)> {
        (0..count)
            .flat_map(|at| {
                [
                    (format!("notes/{at:02}.md"), format!("{text}\n")),
                    (format!("tools/t{at:02}.py"), format!("{text}{at}\n")),
                ]
            })
            .collect()
    };
    let functions = |name: &str| -> String {
        (0..count).fold(String::new(), |text, at| {
            text + &format!("pub fn {name}_{at:02}() {{}}\n")
        })
    };
    let start = files("start");
    let old = functions("old");
    let mut base: Vec<(&str, &str)> = start
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    base.push(("src/many.rs", &old));
    let fixture = Fixture::new(&base);
    for side in ["left", "right"] {
        fixture.git(&["checkout", "-q", "-b", side, "main"]);
        for (path, text) in files(side) {
            if path.starts_with("notes") || side == "left" {
                fixture.write(&path, &text);
            }
        }
        if side == "left" {
            fixture.write("src/many.rs", &functions("new"));
        } else {
            let calls = (0..count).fold(String::new(), |text, at| {
                let again = if at == 0 { 6 } else { 1 };
                text + &format!("    old_{at:02}();\n").repeat(again)
            });
            fixture.write("src/calls.rs", &format!("fn all() {{\n{calls}}}\n"));
        }
        fixture.commit(side);
    }
    let answer = fixture.answer(&["left", "right"]);
    let pair = &answer["pairs"][0];
    for list in ["breaks", "conflicts", "not_read"] {
        assert_eq!(pair[list]["total"], count, "{list}");
        assert_eq!(pair[list]["rows"].as_array().map(Vec::len), Some(20));
    }
    let places = &pair["breaks"]["rows"][0]["places"];
    assert_eq!(places["total"], 6);
    assert_eq!(places["rows"].as_array().map(Vec::len), Some(5));

    let text = succeeded(&fixture.eg(&["left", "right"]), "eg collide");
    assert!(text.contains("21 breaks, 21 conflicts"), "{text}");
    assert_eq!(text.matches("    and 1 more\n").count(), 1, "{text}");
    assert_eq!(text.matches("\n  and 1 more\n").count(), 3, "{text}");
}

#[test]
fn a_moved_file_with_a_conflict_keeps_what_it_declares() {
    let fixture = Fixture::new(&[]);
    fixture.git(&["checkout", "-q", "-b", "left", "main"]);
    fixture.git(&["mv", "src/till.rs", "src/desk.rs"]);
    fixture.write("src/lib.rs", &LIB.replace("mod till", "mod desk"));
    fixture.write(
        "src/desk.rs",
        &TILL.replace("items.first()", "items.iter().next()"),
    );
    fixture.commit("left");
    fixture.git(&["checkout", "-q", "main"]);
    fixture.branch(
        "right",
        &[
            ("src/till.rs", "items.first()", "items.get(0)"),
            (
                "src/till.rs",
                "",
                "\nimpl Item {\n    pub fn extra(&self) {}\n}\n",
            ),
            (
                "src/shop.rs",
                "",
                "\npub fn use_it(item: &Item) {\n    item.extra();\n}\n",
            ),
        ],
    );
    let answer = fixture.answer(&["left", "right"]);
    let pair = &answer["pairs"][0];
    assert_eq!(
        pair["conflicts"]["rows"],
        serde_json::json!(["src/desk.rs"])
    );
    assert_eq!(pair["breaks"]["total"], 0, "{pair}");
}

#[test]
fn refusals_have_codes() {
    let fixture = one_break();
    let refused = |args: &[&str]| {
        let output = fixture.eg(args);
        let answer: Value = serde_json::from_slice(&output.stdout).expect("json");
        assert_eq!(answer["ok"], false);
        (
            output.status.code(),
            answer["error"]["code"].as_str().expect("code").to_owned(),
        )
    };
    assert_eq!(
        refused(&["left", "nowhere"]),
        (Some(2), "missing_commit".to_owned())
    );
    fixture.git(&["checkout", "-q", "--orphan", "island"]);
    fixture.commit("island");
    assert_eq!(
        refused(&["left", "island"]),
        (Some(2), "no_merge_base".to_owned())
    );
    fs::remove_dir_all(fixture.repo.join(".git")).expect("remove .git");
    assert_eq!(
        refused(&["left", "right"]),
        (Some(2), "not_a_git_repo".to_owned())
    );
    // One revision is no pair.
    assert!(!fixture.eg(&["left"]).status.success());
}
