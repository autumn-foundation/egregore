//! The parts of a function pointer and of a trait object.
//!
//! The source and the two manglings of the compiler spell one type in three
//! ways, and all three become the same parts here:
//!
//! | Source | Printed | Printed by Rust 1.95 |
//! | --- | --- | --- |
//! | `dyn Fn(u8) -> P` | `dyn core::ops::function::Fn<(u8,), Output = app::P>` | `dyn core::ops::function::Fn<(u8,)>+Output = app::P` |
//! | `dyn Iterator<Item = P>` | `dyn …::Iterator<Item = app::P>` | `dyn …::Iterator+Item = app::P` |
//! | `dyn Send + Job` | `dyn app::Job + core::marker::Send` | `dyn app::Job+core::marker::Send` |
//!
//! Each text here is without spaces and lifetimes.

use super::frame_name::{is_ident, is_ident_char, split_once_outside, split_outside};

/// `unsafe extern "C" fn(A, B) -> C`
#[derive(Debug, Eq, PartialEq)]
pub struct FnPointer<'t> {
    /// What is before the `fn`.
    pub qualifiers: String,
    pub inputs: Vec<&'t str>,
    pub output: &'t str,
}

/// One trait of a trait object.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Bound<'t> {
    pub path: &'t str,
    pub args: Vec<String>,
    /// The associated types that it sets.
    pub outputs: Vec<(&'t str, &'t str)>,
}

impl<'t> FnPointer<'t> {
    pub fn parse(text: &'t str) -> Option<Self> {
        let (qualifiers, rest) = text.split_at(text.find("fn(")?);
        let (safety, abi) = qualifiers
            .strip_prefix("unsafe")
            .map_or(("", qualifiers), |abi| ("unsafe ", abi.trim_start()));
        let abi = match abi {
            "" | "extern\"Rust\"" => String::new(),
            "extern " => "extern\"C\"".to_owned(),
            // Rust 1.95 prints `C-unwind` as `C.unwind`.
            _ if abi.starts_with("extern\"") => abi.replace('-', "."),
            _ => return None,
        };
        let (inputs, output) = with_output(&rest["fn".len()..]);
        let inputs = list(inputs.strip_prefix('(')?.strip_suffix(')')?)?;
        Some(Self {
            qualifiers: format!("{safety}{abi}"),
            inputs: inputs.into_iter().map(without_name).collect(),
            output,
        })
    }
}

/// The traits of a trait object, sorted by name.
pub fn bounds_of(text: &str) -> Option<Vec<Bound<'_>>> {
    let bounds = text.strip_prefix("dyn")?;
    if bounds.starts_with(is_ident_char) {
        return None;
    }
    let mut found: Vec<Bound<'_>> = Vec::new();
    for part in split_outside(bounds.trim_start(), "+")? {
        // A lifetime leaves nothing.
        if part.is_empty() {
            continue;
        }
        if let Some(output) = split_once_outside(part, "=") {
            // Rust 1.95 prints the associated types behind their trait.
            found.last_mut()?.outputs.push(output);
        } else {
            found.push(Bound::parse(unwrapped(part))?);
        }
    }
    found.sort_by_key(Bound::name);
    (!found.is_empty()).then_some(found)
}

impl<'t> Bound<'t> {
    /// The last part of its path.
    pub fn name(&self) -> &'t str {
        self.path.rsplit("::").next().unwrap_or(self.path)
    }

    fn parse(text: &'t str) -> Option<Self> {
        let Some(at) = text.find(['<', '(']) else {
            return Some(Self {
                path: text,
                args: Vec::new(),
                outputs: Vec::new(),
            });
        };
        let (path, rest) = text.split_at(at);
        if rest.starts_with('(') {
            let (inputs, output) = with_output(rest);
            let inputs = list(inputs.strip_prefix('(')?.strip_suffix(')')?)?;
            let comma = if inputs.len() == 1 { "," } else { "" };
            return Some(Self {
                path,
                args: vec![format!("({}{comma})", inputs.join(","))],
                outputs: vec![("Output", output)],
            });
        }
        let (mut args, mut outputs) = (Vec::new(), Vec::new());
        for arg in list(rest.strip_prefix('<')?.strip_suffix('>')?)? {
            match split_once_outside(arg, "=") {
                Some(output) => outputs.push(output),
                None => args.push(arg.to_owned()),
            }
        }
        Some(Self {
            path,
            args,
            outputs,
        })
    }
}

/// `dyn Job` for `(dyn Job)`. The tuple `(u8,)` stays.
pub fn unwrapped(text: &str) -> &str {
    let mut text = text;
    while let Some(inside) = text
        .strip_prefix('(')
        .and_then(|text| text.strip_suffix(')'))
    {
        let one = split_outside(inside, ",").is_some_and(|parts| parts.len() == 1);
        if inside.is_empty() || !one {
            break;
        }
        text = inside;
    }
    text
}

/// Splits `(A)->B`. A function without an output has the output `()`.
fn with_output(text: &str) -> (&str, &str) {
    split_once_outside(text, "->").unwrap_or((text, "()"))
}

/// The parts between the commas. The last one may have a comma too.
fn list(text: &str) -> Option<Vec<&str>> {
    let mut parts = split_outside(text, ",")?;
    parts.pop_if(|last| last.is_empty());
    Some(parts)
}

/// `u8` for the input `size:u8`.
fn without_name(input: &str) -> &str {
    match input.split_once(':') {
        Some((name, of)) if is_ident(name) && !of.starts_with(':') => of,
        _ => input,
    }
}
