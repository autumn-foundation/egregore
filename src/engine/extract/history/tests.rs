use super::*;

fn listing(files: &[(&str, &str)]) -> Listing {
    let owned = |(path, object): &(&str, &str)| ((*path).to_owned(), (*object).to_owned());
    files.iter().map(owned).collect()
}

#[test]
fn each_changed_file_has_a_line() {
    let before = listing(&[("a", "1"), ("b", "2"), ("c", "3")]);
    let after = listing(&[("b", "2"), ("c", "4"), ("d", "5"), ("e\nf", "6")]);
    assert_eq!(changed(&before, &after), "D a\nM c\nA d");
    assert_eq!(changed(&after, &after), "");
}

#[test]
fn a_manifest_never_leaves_its_directory() {
    let manifests = Manifests::new().unwrap();
    for path in [
        "../Cargo.toml",
        "/tmp/Cargo.toml",
        "a/../../Cargo.toml",
        "a\\b/Cargo.toml",
    ] {
        manifests.put(path, Some(b"x")).unwrap();
    }
    assert_eq!(std::fs::read_dir(manifests.root()).unwrap().count(), 0);
    manifests.put("a/b/Cargo.toml", Some(b"x")).unwrap();
    assert!(manifests.root().join("a/b/Cargo.toml").exists());
    manifests.put("a/b/Cargo.toml", None).unwrap();
    manifests.put("a/b/Cargo.toml", None).unwrap();
    assert!(!manifests.root().join("a/b/Cargo.toml").exists());
}
