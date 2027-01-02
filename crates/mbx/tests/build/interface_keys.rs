//! Interface keys: a library above a crate whose contents changed is restored
//! when nothing that it read has.
//!
//! Only rustc-vrcode writes the lists that they need. Here this test program is
//! the compiler: a script runs it for every compilation, and passes everything
//! else on to the real rustc. It writes the lists in their real formats, and
//! stand-ins for the rest, from sources that say what to write:
//!
//! - `item <key> <hash>`: the crate offers this item.
//! - `use <crate> <key>`: it reads this item of a crate at any level below.
//! - `symbol <key>`: its code links to this symbol.
//! - `code <text>`: what its library contains.
//! - `hidden <text>`: a body that only the hash of its contents shows.
//! - `inlines <crate>`: its library contains that crate's hidden text, which it
//!   lists nowhere. No correct compiler does this.
//! - `no-symbols`: it does not say which symbols its code needs.
//! - `warns-about <crate>`: its warnings quote that crate's source.
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

/// Where the script leaves the arguments for [`fake_rustc`].
const ARGUMENTS: &str = "FAKE_RUSTC_ARGUMENTS";
/// The file to which every compilation adds the name of its crate.
const LOG: &str = "FAKE_RUSTC_LOG";
/// A key and a symbol of the standard library, which nobody can look up.
const STD_KEY: u64 = 0x57d;

/// Not a test of its own: the compiler of the others.
#[test]
fn fake_rustc() {
    let Some(file) = std::env::var_os(ARGUMENTS) else {
        return;
    };
    let arguments = std::fs::read(file)
        .unwrap()
        .split(|&byte| byte == 0)
        .map(|argument| {
            std::ffi::OsString::from_vec(argument.to_vec())
                .into_string()
                .unwrap()
        })
        .collect::<Vec<_>>();
    compile(&arguments);
}

/// The value of every `--name value` and `--name=value`.
fn values<'a>(arguments: &'a [String], name: &str) -> Vec<&'a str> {
    let mut values = Vec::new();
    for (index, argument) in arguments.iter().enumerate() {
        if argument == name {
            values.push(arguments[index + 1].as_str());
        } else if let Some(value) = argument
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix('='))
        {
            values.push(value);
        }
    }
    values
}

fn numbers(numbers: impl IntoIterator<Item = u64>) -> Vec<u8> {
    numbers.into_iter().flat_map(u64::to_le_bytes).collect()
}

fn crate_name(artifact: &Path) -> &str {
    let stem = artifact.file_stem().unwrap().to_str().unwrap();
    stem.strip_prefix("lib").unwrap().split('-').next().unwrap()
}

fn hash_of(value: impl std::hash::Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn compile(arguments: &[String]) {
    let name = values(arguments, "--crate-name")[0];
    let out_dir = PathBuf::from(values(arguments, "--out-dir")[0]);
    let codegen = [values(arguments, "-C"), values(arguments, "--codegen")].concat();
    let extra = codegen
        .iter()
        .find_map(|option| option.strip_prefix("extra-filename="))
        .unwrap_or_default();
    let source = arguments
        .iter()
        .find(|argument| argument.ends_with(".rs"))
        .unwrap();
    let text = std::fs::read_to_string(source).unwrap();
    let words = text
        .lines()
        .map(|line| line.split(' ').collect::<Vec<_>>())
        .collect::<Vec<_>>();
    let keys = |kind: &str| {
        words
            .iter()
            .filter(|line| line[0] == kind)
            .map(|line| line[1].parse::<u64>().unwrap())
            .collect::<BTreeSet<_>>()
    };

    // Every crate below, at any level, as rustc finds them.
    let mut below = BTreeMap::new();
    let mut pending = values(arguments, "--extern")
        .iter()
        // As rustc does.
        .filter_map(|value| std::fs::canonicalize(value.split_once('=')?.1).ok())
        .collect::<Vec<_>>();
    while let Some(artifact) = pending.pop() {
        let rmeta = artifact.with_extension("rmeta");
        let used = std::fs::read(rmeta.with_extension("used")).unwrap();
        let end = used.windows(2).position(|pair| pair == b"\n\n").unwrap();
        pending.extend(
            std::str::from_utf8(&used[..end])
                .unwrap()
                .lines()
                .map(|line| PathBuf::from(line.splitn(3, ' ').nth(2).unwrap()))
                .filter(|path| !path.starts_with("/toolchain")),
        );
        below.insert(crate_name(&rmeta).to_string(), rmeta);
    }

    let mut log = std::fs::File::options()
        .create(true)
        .append(true)
        .open(std::env::var_os(LOG).unwrap())
        .unwrap();
    std::io::Write::write_all(&mut log, format!("{name}\n").as_bytes()).unwrap();

    let output = |extension: &str| out_dir.join(format!("lib{name}{extra}.{extension}"));
    let mut offered = BTreeMap::new();
    for line in words.iter().filter(|line| line[0] == "item") {
        offered.insert(line[1].parse::<u64>().unwrap(), hash_of(line[2]));
    }
    let items = numbers(
        std::iter::once(offered.len() as u64)
            .chain(offered.iter().flat_map(|(&key, &hash)| [key, hash])),
    );
    let items = [numbers([hash_of(&items)]), items].concat();
    std::fs::write(output("items"), items).unwrap();

    // The metadata: a crate hash of its name, a hash of all contents, and what
    // it offers.
    let contents = below
        .values()
        .map(|rmeta| std::fs::read(rmeta).unwrap())
        .collect::<Vec<_>>();
    let shown = text
        .lines()
        .filter(|line| !line.starts_with("hidden "))
        .collect::<Vec<_>>()
        .join("\n");
    let metadata = [
        b"rust\0\0\0\x0b".to_vec(),
        vec![0; 16],
        numbers([hash_of(name), 1]),
        numbers([hash_of((&text, &contents)), hash_of((&contents, &text))]),
        shown.clone().into_bytes(),
    ]
    .concat();
    std::fs::write(output("rmeta"), &metadata).unwrap();
    let mut library = metadata;
    for line in words.iter().filter(|line| line[0] == "inlines") {
        library.extend(std::fs::read(below[line[1]].with_extension("hidden")).unwrap());
    }
    std::fs::write(output("rlib"), library).unwrap();
    // For `inlines` alone. Nothing caches it.
    let hidden = text
        .lines()
        .filter(|line| line.starts_with("hidden "))
        .collect::<String>();
    std::fs::write(output("hidden"), hidden).unwrap();

    let mut lines = format!(
        "{STD_KEY:016x} 1 /toolchain/lib/rustlib/{}/lib/libstd-1.rlib\n",
        std::env::consts::ARCH
    );
    let mut read = numbers([STD_KEY]);
    for (krate, rmeta) in &below {
        let keys = words
            .iter()
            .filter(|line| line[0] == "use" && line[1] == krate)
            .map(|line| line[2].parse::<u64>().unwrap())
            .collect::<BTreeSet<_>>();
        lines += &format!(
            "{:016x} {} {}\n",
            hash_of(krate),
            keys.len(),
            rmeta.display()
        );
        read.extend(numbers(keys));
    }
    std::fs::write(output("used"), [lines.as_bytes(), b"\n", &read].concat()).unwrap();
    let _ = std::fs::remove_file(output("symbols"));
    if !words.iter().any(|line| line[0] == "no-symbols") {
        let symbols = keys("symbol").into_iter().chain([STD_KEY]);
        std::fs::write(output("symbols"), numbers(symbols)).unwrap();
    }

    let dep_info = out_dir.join(format!("{name}{extra}.d"));
    let rules = [dep_info.clone(), output("rmeta"), output("rlib")]
        .map(|path| format!("{}: {source}\n\n", path.display()))
        .concat();
    std::fs::write(dep_info, format!("{rules}{source}:\n")).unwrap();

    for line in words.iter().filter(|line| line[0] == "warns-about") {
        // Relative to the workspace, where Cargo starts the compiler.
        let quoted = format!("{}/src/lib.rs", line[1]);
        assert!(Path::new(&quoted).is_file());
        eprintln!(
            "{}",
            serde_json::json!({
                "$message_type": "diagnostic",
                "message": "a macro of another crate",
                "code": null,
                "level": "warning",
                "spans": [{ "file_name": quoted, "text": [] }],
                "children": [],
                "rendered": "warning: a macro of another crate\n",
            })
        );
    }
}

/// A workspace of libraries, each compiled by [`fake_rustc`] into its own
/// target directory, and a store that another workspace can share.
struct Workspace {
    directory: tempfile::TempDir,
    store: std::rc::Rc<tempfile::TempDir>,
}

impl Workspace {
    /// `crates` are names and the names of the crates that each depends on.
    fn new(crates: &[(&str, &[&str])]) -> Self {
        Self::sharing(std::rc::Rc::new(tempfile::tempdir().unwrap()), crates)
    }

    fn sharing(store: std::rc::Rc<tempfile::TempDir>, crates: &[(&str, &[&str])]) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let members = crates
            .iter()
            .map(|(name, _)| format!("{name:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        std::fs::write(
            root.join("Cargo.toml"),
            format!("[workspace]\nresolver = \"2\"\nmembers = [{members}]\n"),
        )
        .unwrap();
        for (name, dependencies) in crates {
            let dependencies = dependencies
                .iter()
                .map(|name| format!("{name} = {{ path = \"../{name}\" }}\n"))
                .collect::<String>();
            std::fs::create_dir_all(root.join(name).join("src")).unwrap();
            std::fs::write(
                root.join(name).join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[dependencies]\n{dependencies}"
                ),
            )
            .unwrap();
            std::fs::write(root.join(name).join("src/lib.rs"), "").unwrap();
        }
        generate_lockfile(root);

        // Cargo asks about the target with the flags of the build, which the
        // real compiler does not know.
        let script = root.join("rustc");
        std::fs::write(
            &script,
            r#"#!/bin/sh
compiles=0
for argument do
    shift
    case "$argument" in
        -Zinterface-hash) continue ;;
        --out-dir|--out-dir=*) compiles=1 ;;
    esac
    set -- "$@" "$argument"
done
if [ "$compiles" = 0 ]; then
    exec "$FAKE_RUSTC_REAL" "$@"
fi
FAKE_RUSTC_ARGUMENTS=$(mktemp "$FAKE_RUSTC_TEMPORARY/arguments.XXXXXX") || exit 1
export FAKE_RUSTC_ARGUMENTS
for argument do printf '%s\0' "$argument"; done > "$FAKE_RUSTC_ARGUMENTS"
exec "$FAKE_RUSTC_PROGRAM" --exact interface_keys::fake_rustc --nocapture > /dev/null
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir(root.join("temporary")).unwrap();
        Self { directory, store }
    }

    fn root(&self) -> &Path {
        self.directory.path()
    }

    fn write(&self, name: &str, source: &str) {
        std::fs::write(self.root().join(name).join("src/lib.rs"), source).unwrap();
    }

    /// Build with these settings. Returns the compiled crates, sorted, the
    /// statistics, and what mbx said.
    fn build(&self, settings: &[(&str, &str)]) -> (Vec<String>, serde_json::Value, String) {
        let path = |name: &str| self.root().join(name).to_str().unwrap().to_string();
        let log = path("compiled");
        let _ = std::fs::remove_file(&log);
        let program = std::env::current_exe().unwrap();
        let real = which::which("rustc").unwrap();
        let (rustc, temporary) = (path("rustc"), path("temporary"));
        let settings = [
            ("RUSTC", rustc.as_str()),
            ("RUSTFLAGS", "-Zinterface-hash"),
            ("FAKE_RUSTC_REAL", real.to_str().unwrap()),
            ("FAKE_RUSTC_PROGRAM", program.to_str().unwrap()),
            ("FAKE_RUSTC_TEMPORARY", temporary.as_str()),
            (LOG, log.as_str()),
            ("MBX_TARGET_VIEWS", "0"),
            ("MBX_LEARNED_INCREMENTAL", "0"),
            ("CARGO_INCREMENTAL", "0"),
        ]
        .iter()
        .chain(settings)
        .copied()
        .collect::<Vec<_>>();
        let (stats, stderr) = build_with(
            self.root(),
            self.store.path(),
            &self.root().join("stats.json"),
            &settings,
        );
        let mut compiled = std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>();
        compiled.sort();
        (compiled, stats, stderr)
    }

    fn artifact(&self, name: &str, extension: &str) -> PathBuf {
        let start = format!("lib{name}-");
        let found = find_files(&self.root().join("target"), |path| {
            path.extension().is_some_and(|found| found == extension)
                && file_name_is(path, |name| name.starts_with(&start))
        });
        assert_eq!(found.len(), 1, "{name}.{extension}: {found:?}");
        found.into_iter().next().unwrap()
    }

    /// The events of these types in the last build, as type and crate.
    fn interface_events(&self) -> Vec<(String, String)> {
        let sessions = find_files(&self.store.path().join("actions/sessions"), |path| {
            path.extension().is_some_and(|found| found == "jsonl")
        });
        let newest = sessions
            .into_iter()
            .max_by_key(|path| std::fs::metadata(path).unwrap().modified().unwrap())
            .unwrap();
        let mut events = std::fs::read_to_string(newest)
            .unwrap()
            .lines()
            .filter_map(|line| {
                let event = serde_json::from_str::<serde_json::Value>(line).ok()?;
                let kind = event["type"].as_str()?;
                kind.starts_with("interface_").then(|| {
                    (
                        kind.to_string(),
                        event["crate_name"].as_str().unwrap().to_string(),
                    )
                })
            })
            .collect::<Vec<_>>();
        events.sort();
        events
    }
}

const RESTORE: &[(&str, &str)] = &[("MBX_INTERFACE_KEYS", "1")];
const SHADOW: &[(&str, &str)] = &[("MBX_INTERFACE_KEYS", "shadow")];

const BASE: &str = "item 1 one\nitem 2 two\nitem 3 three\n";
const ABOVE: &str = "item 1 one\nuse base 1\nsymbol 3\ncode above\n";

/// `above` reads item 1 of `base` and links to its item 3.
fn base_and_above() -> Workspace {
    let workspace = Workspace::new(&[("base", &[]), ("above", &["base"])]);
    workspace.write("base", BASE);
    workspace.write("above", ABOVE);
    assert_eq!(workspace.build(&[]).0, ["above", "base"]);
    workspace
}

fn edited(body: &str) -> String {
    format!("{BASE}hidden {body}\n")
}

#[test]
fn a_dependent_is_restored_when_nothing_it_read_has_changed() {
    let workspace = base_and_above();
    workspace.write("base", &edited("first"));
    let (compiled, stats, stderr) = workspace.build(RESTORE);
    assert_eq!(compiled, ["base"], "{stats}\n{stderr}");
    assert_eq!(count(&stats, "interface_hits"), 1, "{stats}");
    assert_eq!(
        workspace.interface_events(),
        [("interface_hit".to_string(), "above".to_string())]
    );
    let explained = mbx_explain(&workspace);
    assert!(
        explained.contains("interface_hit") && explained.contains("  above"),
        "{explained}"
    );
    for extension in ["rmeta", "rlib", "items", "used", "symbols"] {
        assert!(workspace.artifact("above", extension).is_file());
    }

    // Asked for nothing, mbx restores nothing by an interface key.
    workspace.write("base", &edited("second"));
    let (compiled, stats, _) = workspace.build(&[]);
    assert_eq!(compiled, ["above", "base"], "{stats}");
    assert_eq!(count(&stats, "interface_hits"), 0, "{stats}");
}

/// Metadata carries a hash of all that was below it. Where each of two stores
/// restored another earlier result for the same crates, whatever is above them
/// had another exact key on each, and a program has no other.
#[test]
fn a_result_restored_by_its_interface_key_is_then_found_by_the_exact_one() {
    let workspace = base_and_above();
    let original = std::fs::read(workspace.artifact("above", "rmeta")).unwrap();
    workspace.write("base", &edited("first"));
    let (compiled, stats, stderr) = workspace.build(RESTORE);
    assert_eq!(compiled, ["base"], "{stats}\n{stderr}");

    // Another checkout asks for no interface key, and gets the same bytes.
    let other = Workspace::sharing(
        workspace.store.clone(),
        &[("base", &[]), ("above", &["base"])],
    );
    other.write("base", &edited("first"));
    other.write("above", ABOVE);
    let (compiled, stats, stderr) = other.build(&[]);
    assert!(compiled.is_empty(), "{compiled:?}\n{stats}\n{stderr}");
    assert_eq!(count(&stats, "interface_hits"), 0, "{stats}");
    assert_eq!(
        std::fs::read(other.artifact("above", "rmeta")).unwrap(),
        original
    );

    // An edit that it does read is compiled as ever.
    other.write("base", &edited("first").replace("one", "changed"));
    assert_eq!(other.build(RESTORE).0, ["above", "base"]);
}

fn mbx_explain(workspace: &Workspace) -> String {
    let output = mbx_command()
        .current_dir(workspace.root())
        .args(["explain", "--last"])
        .env("MBX_CACHE_DIR", workspace.store.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    [output.stdout, output.stderr]
        .map(|text| String::from_utf8_lossy(&text).into_owned())
        .concat()
}

#[test]
fn a_dependent_is_compiled_when_something_it_read_has_changed() {
    let workspace = base_and_above();
    for (base, expected) in [
        // Nobody reads item 2.
        (BASE.replace("two", "changed"), &["base"][..]),
        (BASE.replace("one", "changed"), &["above", "base"]),
        // The symbol that it links to is gone.
        (BASE.replace("item 3 three\n", ""), &["above", "base"]),
    ] {
        workspace.write("base", &base);
        let (compiled, stats, stderr) = workspace.build(RESTORE);
        assert_eq!(compiled, expected, "{base}\n{stats}\n{stderr}");
    }
}

#[test]
fn an_exact_result_is_preferred() {
    let workspace = base_and_above();
    std::fs::remove_dir_all(workspace.root().join("target")).unwrap();
    let (compiled, stats, _) = workspace.build(RESTORE);
    assert!(compiled.is_empty(), "{compiled:?}");
    assert_eq!(count(&stats, "hits"), 2, "{stats}");
    assert_eq!(count(&stats, "interface_hits"), 0, "{stats}");
    assert!(workspace.interface_events().is_empty());
}

#[test]
fn a_shadow_build_compiles_and_compares() {
    let workspace = base_and_above();
    workspace.write("base", &edited("first"));
    let (compiled, stats, stderr) = workspace.build(SHADOW);
    assert_eq!(compiled, ["above", "base"]);
    assert_eq!(
        count(&stats, "interface_shadow_matches"),
        1,
        "{stats}\n{stderr}"
    );
    assert_eq!(count(&stats, "interface_shadow_mismatches"), 0, "{stats}");
    assert_eq!(count(&stats, "interface_hits"), 0, "{stats}");
    assert_eq!(
        workspace.interface_events(),
        [("interface_shadow_match".to_string(), "above".to_string())]
    );
}

#[test]
fn a_shadow_build_names_the_crate_that_would_have_been_wrong() {
    let workspace = base_and_above();
    workspace.write("base", &edited("a text that ends up in the library above"));
    workspace.write("above", &format!("{ABOVE}inlines base\n"));
    workspace.build(&[]);
    workspace.write(
        "base",
        &edited("another text that ends up in the library above"),
    );
    let (compiled, stats, stderr) = workspace.build(SHADOW);
    assert_eq!(compiled, ["above", "base"]);
    assert_eq!(count(&stats, "interface_shadow_matches"), 0, "{stats}");
    assert_eq!(count(&stats, "interface_shadow_mismatches"), 1, "{stats}");
    assert!(
        stderr.contains("the interface key of above found another result"),
        "{stderr}"
    );
    assert!(stderr.contains(".rlib has different contents"), "{stderr}");
    assert_eq!(
        workspace.interface_events(),
        [("interface_shadow_mismatch".to_string(), "above".to_string())]
    );
}

/// `top` reads an item of `base`, which it only loads through `middle`.
/// `middle` does not, so it is restored with the bytes it had, and `top` sees
/// the same `middle` as before the change.
#[test]
fn a_change_two_levels_below_is_not_missed() {
    let workspace = Workspace::new(&[("base", &[]), ("middle", &["base"]), ("top", &["middle"])]);
    workspace.write("base", BASE);
    workspace.write("middle", "item 1 one\nuse base 1\n");
    workspace.write("top", "use middle 1\nuse base 2\n");
    workspace.build(&[]);
    let middle = std::fs::read(workspace.artifact("middle", "rmeta")).unwrap();

    workspace.write("base", &edited("first"));
    let (compiled, stats, _) = workspace.build(RESTORE);
    assert_eq!(compiled, ["base"], "{stats}");
    assert_eq!(count(&stats, "interface_hits"), 2, "{stats}");

    workspace.write("base", &BASE.replace("two", "changed"));
    let (compiled, stats, stderr) = workspace.build(RESTORE);
    assert_eq!(compiled, ["base", "top"], "{stats}\n{stderr}");
    assert_eq!(
        std::fs::read(workspace.artifact("middle", "rmeta")).unwrap(),
        middle
    );
    // What was stored for `top` is what belongs to the crates as they are now.
    std::fs::remove_dir_all(workspace.root().join("target")).unwrap();
    let (compiled, stats, _) = workspace.build(RESTORE);
    assert!(compiled.is_empty(), "{compiled:?} {stats}");
}

#[test]
fn a_crate_that_does_not_list_its_symbols_is_compiled() {
    let workspace = base_and_above();
    workspace.write("above", &format!("{ABOVE}no-symbols\n"));
    workspace.build(&[]);
    assert!(
        !workspace
            .artifact("above", "rmeta")
            .with_extension("symbols")
            .exists()
    );
    workspace.write("base", &edited("first"));
    let (compiled, stats, _) = workspace.build(RESTORE);
    assert_eq!(compiled, ["above", "base"], "{stats}");

    // Its exact key works as ever, and restores the absence too.
    std::fs::write(
        workspace
            .artifact("above", "rmeta")
            .with_extension("symbols"),
        "left behind",
    )
    .unwrap();
    std::fs::remove_file(workspace.artifact("above", "rmeta")).unwrap();
    std::fs::remove_file(workspace.artifact("above", "rlib")).unwrap();
    let (compiled, stats, _) = workspace.build(RESTORE);
    assert!(compiled.is_empty(), "{compiled:?} {stats}");
    assert!(
        !workspace
            .artifact("above", "rmeta")
            .with_extension("symbols")
            .exists()
    );
}

#[test]
fn a_result_of_another_checkout_names_the_files_of_this_one() {
    let first = base_and_above();
    let second = Workspace::sharing(first.store.clone(), &[("base", &[]), ("above", &["base"])]);
    second.write("base", &edited("of the second checkout"));
    second.write("above", ABOVE);
    let (compiled, stats, stderr) = second.build(RESTORE);
    assert_eq!(compiled, ["base"], "{stats}\n{stderr}");
    let used = std::fs::read(second.artifact("above", "used")).unwrap();
    let base = second.artifact("base", "rmeta");
    let base = base.as_os_str().as_bytes();
    let base = base.strip_prefix(b"/private").unwrap_or(base);
    assert!(
        used.windows(base.len()).any(|part| part == base),
        "{}",
        String::from_utf8_lossy(&used)
    );
    let first = first.root().file_name().unwrap().as_bytes();
    assert!(!used.windows(first.len()).any(|part| part == first));
}

/// A warning shows lines of a macro's source, though the macro itself is as
/// it was.
#[test]
fn a_quoted_source_is_an_input() {
    let workspace = base_and_above();
    workspace.write("above", &format!("{ABOVE}warns-about base\n"));
    workspace.build(&[]);
    workspace.write("base", &edited("a comment beside the macro"));
    let (compiled, stats, _) = workspace.build(RESTORE);
    assert_eq!(compiled, ["above", "base"], "{stats}");
}

/// The settings that a local build has. An edited crate then keeps private
/// state, and what is above it is where interface keys matter most.
#[test]
fn a_dependent_of_a_crate_with_private_state_is_restored() {
    const LEARNED: &[(&str, &str)] = &[
        ("MBX_LEARNED_INCREMENTAL", "1"),
        ("MBX_INTERFACE_KEYS", "1"),
    ];
    let workspace = Workspace::new(&[("base", &[]), ("above", &["base"])]);
    workspace.write("base", BASE);
    workspace.write("above", ABOVE);
    assert_eq!(workspace.build(LEARNED).0, ["above", "base"]);
    for body in ["first", "second", "third"] {
        workspace.write("base", &edited(body));
        let (compiled, stats, stderr) = workspace.build(LEARNED);
        assert_eq!(compiled, ["base"], "{body}: {stats}\n{stderr}");
    }
}
