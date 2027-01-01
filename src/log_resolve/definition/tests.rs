use super::*;

const fn named<'a>(name: &'a str, kind: &'a str) -> Named<'a> {
    Named {
        name,
        kind: Some(kind),
        signature: None,
    }
}

fn place() -> Place {
    Place {
        repo: "r".to_owned(),
        krate: Some("app".to_owned()),
    }
}

fn path(symbol: Named<'_>, around: &[Named<'_>]) -> Option<String> {
    let found = Definition::of(symbol, around, place())?;
    let block = found.block.map(|block| {
        let module = block.module.join("::");
        let of_trait = block.of_trait.unwrap_or_default();
        let parameters = block.parameters.join(",");
        format!("[{module}|{parameters}|{of_trait}|{}]::", block.self_type)
    });
    Some(format!(
        "{}{}",
        block.unwrap_or_default(),
        found.path.join("::")
    ))
}

#[test]
fn the_symbols_around_one_complete_its_path() {
    let outer = named("a::outer", "function");
    let inner = named("a::q::inner", "function");
    assert_eq!(path(inner, &[outer]).unwrap(), "a::outer::q::inner");
    let job = named("a::Job", "trait");
    assert_eq!(
        path(named("a::stop", "function"), &[job]).unwrap(),
        "a::Job::stop"
    );
    let block = named(
        "a::impl<'x, T: Fn(u8) -> u8, const N: usize> b::Job<T> for Pool<T, N> where T: Copy",
        "impl",
    );
    assert_eq!(
        path(
            named("a::q::inner", "function"),
            &[outer, block, named("a::x::run", "method")]
        )
        .unwrap(),
        "[a|T,N|b::Job<T>|Pool<T, N>]::run::q::inner"
    );
}

#[test]
fn what_never_runs_has_no_path() {
    assert_eq!(path(named("a::Pool", "struct"), &[]), None);
    assert_eq!(path(named("a::Pool::run", "method"), &[]), None);
    let declared = Named {
        signature: Some("fn run(&self);"),
        ..named("a::run", "function")
    };
    assert_eq!(path(declared, &[named("a::Job", "trait")]), None);
}

fn crate_of(path: &str, package: &str, manifest: &str) -> String {
    let home = Home::new(path, package, manifest, &[]);
    home.places("r")[0].0.krate.clone().unwrap()
}

#[test]
fn a_symbol_has_a_path_in_each_crate() {
    let paths = ["one", "two::x::y"].map(str::to_owned);
    let home = Home::new("src/cli/a.rs", "app", "Cargo.toml", &paths);
    let found = |name: &str| -> Vec<String> {
        let types = home.types(name, "r").into_iter();
        types
            .map(|found| format!("{} {}", found.place.krate.unwrap(), found.path.join("::")))
            .collect()
    };
    assert_eq!(found("cli::a::b::T"), ["one b::T", "two x::y::b::T"]);
    // A name that is not of the file stays.
    assert_eq!(found("cli::ab::T"), ["one cli::ab::T", "two cli::ab::T"]);
    let block = named("cli::a::impl super::Job for T", "impl");
    let method = named("cli::a::Job for T::go", "method");
    let found = home.definitions(method, &[block], "r");
    let modules: Vec<String> = found
        .iter()
        .map(|found| found.block.as_ref().unwrap().module.join("::"))
        .collect();
    assert_eq!(modules, ["", "x::y"]);
}

#[test]
fn a_target_with_its_own_file_is_its_own_crate() {
    let of = |path: &str| crate_of(path, "my-app", "crates/my/Cargo.toml");
    assert_eq!(of("crates/my/src/lib.rs"), "my_app");
    assert_eq!(of("crates/my/src/a/bin/b.rs"), "my_app");
    assert_eq!(of("crates/my/src/bin/other-tool.rs"), "other_tool");
    assert_eq!(of("crates/my/src/bin/tool/main.rs"), "tool");
    assert_eq!(of("crates/my/tests/it.rs"), "it");
    assert_eq!(of("crates/my/build.rs"), "build_script_build");
    assert_eq!(crate_of("src/lib.rs", "app", "Cargo.toml"), "app");
}

#[test]
fn types_fit_as_the_compiler_prints_them() {
    let block = Block::parse("impl<T> X for Y<T>").unwrap();
    let place = place();
    let scope = Scope {
        block: &block,
        place: &place,
        types: &[],
    };
    let fit = |shown: &str, written: &str| scope.type_fit(&tight(shown), &tight(written), false);
    for (shown, written, expected) in [
        ("app::Pool", "Pool", Fit::Exact),
        ("app::Pool<u32>", "Pool<u32>", Fit::Exact),
        ("app::Pool<u32>", "Pool<T>", Fit::General),
        ("app::Pool<u32>", "Pool<u64>", Fit::No),
        ("app::Pool<u32, std::A>", "Pool<u32>", Fit::Unknown),
        ("app::Pool<u32, std::A>", "Pool<u64>", Fit::No),
        ("app::Pool", "Pool<u8>", Fit::Unknown),
        ("app::Eq", "Eq<Y<T>>", Fit::General),
        ("&mut app::Pool", "&'a mut Pool", Fit::Exact),
        ("&app::Pool", "&T", Fit::General),
        ("&app::Pool", "Pool", Fit::No),
        ("[u8; 4_usize]", "[u8; 4]", Fit::Exact),
        ("(u8, app::Pool)", "(T, Pool)", Fit::General),
        ("(u8, app::a::P)", "(u8, a::P)", Fit::Exact),
        ("(u8, app::a::P)", "(u8, b::P)", Fit::Unknown),
        ("(u8, app::a::P)", "(P, u8)", Fit::No),
        ("[app::a::P; 4]", "[b::P; 4]", Fit::Unknown),
        ("std::io::error::Error", "io::Error", Fit::Exact),
        ("std::io::error::Error", "std::fmt::Error", Fit::Unknown),
        ("app::Ref", "Ref<'_>", Fit::Exact),
        ("fn(app::Pool)", "fn(Pool)", Fit::Exact),
        ("fn(app::Pool)", "fn(T)", Fit::General),
        ("fn(app::a::P)", "fn(b::P)", Fit::Unknown),
        ("fn(u8)", "fn(size: u8,) -> ()", Fit::Exact),
        ("fn(app::Pool)", "fmt::Pool<T>", Fit::No),
        ("extern \"C\" fn()", "extern fn()", Fit::Exact),
        ("fn()", "extern \"Rust\" fn()", Fit::Exact),
        (
            "extern \"C.unwind\" fn()",
            "extern \"C-unwind\" fn()",
            Fit::Exact,
        ),
        ("&'a dyn app::Job + 'a", "&'a (dyn Job + 'a)", Fit::Bare),
        (
            "(&dyn app::Job + 'a, u8)",
            "(&(dyn Job + 'a), u8)",
            Fit::Bare,
        ),
        (
            "(&dyn app::Job + 'a, u8)",
            "(&(dyn Job + 'a), u16)",
            Fit::No,
        ),
        ("dyn app::Sub<Item = u8>", "dyn Sub", Fit::Unknown),
        (
            "dyn dep::Send + core::marker::Send",
            "dyn std::marker::Send + dep::Send",
            Fit::Exact,
        ),
        (
            "dyn dep::Send + core::marker::Send",
            "dyn dep::Send + dep::Sync",
            Fit::No,
        ),
        ("app::Pool", "(Pool)", Fit::Exact),
        ("(app::Pool,)", "(Pool)", Fit::No),
        ("std::fmt::Error", "::std::fmt::Error", Fit::Exact),
    ] {
        assert_eq!(fit(shown, written), expected, "{shown} and {written}");
    }
}

#[test]
fn a_trait_is_told_from_another_with_its_name() {
    let block = Block::parse("impl X for Y").unwrap();
    let place = place();
    let scope = Scope {
        block: &block,
        place: &place,
        types: &[],
    };
    let fit = |shown: &str, written: &str| scope.type_fit(&tight(shown), &tight(written), true);
    for (shown, written, expected) in [
        ("core::fmt::Write", "std::fmt::Write", Fit::Exact),
        ("core::fmt::Write", "Write", Fit::Bare),
        ("std::io::Write", "std::fmt::Write", Fit::Unknown),
        ("std::io::Write", "fmt::Write", Fit::Unknown),
        (
            "serde_core::ser::Serialize",
            "serde::Serialize",
            Fit::General,
        ),
        (
            "tokio::io::async_read::AsyncRead",
            "futures::io::AsyncRead",
            Fit::Unknown,
        ),
        ("core::cmp::PartialEq", "PartialEq<u8>", Fit::Unknown),
        ("core::cmp::PartialEq", "PartialEq<Y>", Fit::General),
        ("core::cmp::PartialEq<u8>", "PartialEq", Fit::Unknown),
        ("core::cmp::PartialEq", "PartialEq", Fit::Bare),
    ] {
        assert_eq!(fit(shown, written), expected, "{shown} and {written}");
    }
}
