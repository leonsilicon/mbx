use super::*;
use crate::{ActionInput, CompilerIdentity, RustcDepInfo};
use mbx_cache_core::NoFileDigestCache;
use std::ffi::OsString;

/// What `.items` says of a crate.
#[derive(Clone, Default)]
struct Offers {
    items: Vec<(u64, u64)>,
    impls: Vec<(u64, u64, u64)>,
}

impl Offers {
    fn items(items: &[(u64, u64)]) -> Self {
        Self {
            items: items.to_vec(),
            impls: Vec::new(),
        }
    }

    fn bytes(&self) -> Vec<u8> {
        let mut rest = vec![self.items.len() as u64];
        rest.extend(self.items.iter().flat_map(|&(key, hash)| [key, hash]));
        rest.extend(self.impls.iter().flat_map(|&(ty, of, hash)| [ty, of, hash]));
        let rest = numbers_to_bytes(&rest);
        let header: [u8; 8] = CacheDigest::blake3(&rest).hash.as_bytes()[..8]
            .try_into()
            .unwrap();
        [&header[..], &rest].concat()
    }
}

fn numbers_to_bytes(numbers: &[u64]) -> Vec<u8> {
    numbers
        .iter()
        .flat_map(|number| number.to_le_bytes())
        .collect()
}

const LIBRARY: &[&str] = &["--crate-type=lib", "--emit=dep-info,metadata,link"];
const CHECK: &[&str] = &["--crate-type=lib", "--emit=dep-info,metadata"];

/// A checkout in which `top` is compiled, above whatever crates a test adds.
struct Checkout {
    _directory: tempfile::TempDir,
    root: PathBuf,
}

impl Checkout {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("target/debug/deps")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "the source of top").unwrap();
        Self {
            _directory: directory,
            root,
        }
    }

    fn artifact(&self, name: &str, extension: &str) -> PathBuf {
        self.root
            .join(format!("target/debug/deps/lib{name}-1.{extension}"))
    }

    /// Compile a crate below. `content` is what its metadata holds besides what
    /// it offers: a body that nobody can inline, or the content of the crates
    /// that it was compiled against.
    fn write_crate(&self, name: &str, content: &str, offers: &Offers) {
        let mut rmeta = METADATA_HEADER.to_vec();
        rmeta.resize(CRATE_HASH.start, 0);
        rmeta.extend(format!("{name:_<16}").as_bytes());
        rmeta.extend(content.as_bytes());
        std::fs::write(self.artifact(name, "rmeta"), &rmeta).unwrap();
        std::fs::write(self.artifact(name, "rlib"), &rmeta).unwrap();
        std::fs::write(self.artifact(name, "items"), offers.bytes()).unwrap();
        self.write_used(name, &[]);
    }

    /// The `.used` of `reader`: each crate below it, and the keys it read.
    fn write_used(&self, reader: &str, crates: &[(&str, &[u64])]) {
        let list = crates
            .iter()
            .map(|(name, keys)| (self.artifact(name, "rmeta"), *keys))
            .collect::<Vec<_>>();
        std::fs::write(self.artifact(reader, "used"), used_bytes(&list)).unwrap();
    }

    fn invocation(&self, kind: &[&str], externs: &[&str]) -> RustcInvocation {
        let mut arguments = vec![
            "--crate-name=top".to_string(),
            "-Zinterface-hash".into(),
            "-Cextra-filename=-1".into(),
            "--out-dir=target/debug/deps".into(),
            "-Ldependency=target/debug/deps".into(),
        ];
        arguments.extend(kind.iter().map(ToString::to_string));
        arguments.extend(
            externs
                .iter()
                .map(|name| format!("--extern={name}=target/debug/deps/lib{name}-1.rmeta")),
        );
        arguments.push("src/lib.rs".into());
        let arguments = arguments.iter().map(OsString::from).collect::<Vec<_>>();
        RustcInvocation::parse(&arguments).unwrap()
    }

    fn mappings(&self) -> Vec<PathMapping> {
        vec![
            PathMapping::new(self.root.join("target"), "target"),
            PathMapping::new(&self.root, "workspace"),
        ]
    }

    fn context(&self, inputs: Vec<ActionInput>) -> ActionContext {
        ActionContext {
            compiler: CompilerIdentity {
                toolchain: "nightly".into(),
                rustc_version: "rustc 1.103.0-nightly (rustc-vrcode-test)".into(),
                host: "aarch64-apple-darwin".into(),
                driver: None,
            },
            working_dir: self.root.clone(),
            path_mappings: self.mappings(),
            environment: BTreeMap::new(),
            portable_environment: BTreeSet::new(),
            inputs,
        }
    }

    /// Everything that the exact key of a finished compilation names.
    fn discover(&self, invocation: &RustcInvocation) -> DiscoveredInputs {
        let dep_info = RustcDepInfo {
            files: vec!["src/lib.rs".into()],
            environment: BTreeMap::new(),
        };
        let outputs = invocation.outputs(&self.root).unwrap();
        invocation
            .discover_inputs_with_mappings(
                &dep_info,
                &self.root,
                &self.mappings(),
                &NoFileDigestCache,
            )
            .unwrap()
            .with_upstream_crates(
                invocation.upstream_crates(&self.root, &outputs).unwrap(),
                &NoFileDigestCache,
            )
            .unwrap()
    }

    fn exact_key(&self, invocation: &RustcInvocation) -> CacheDigest {
        let mut context = self.context(Vec::new());
        self.discover(invocation).apply_to(&mut context).unwrap();
        invocation.action(context).unwrap().digest
    }

    fn try_witness(
        &self,
        invocation: &RustcInvocation,
        symbols: Option<&[u64]>,
    ) -> Result<InterfaceWitness, BypassReason> {
        let used = std::fs::read(self.artifact("top", "used")).unwrap();
        // As it is stored, without the path of this checkout.
        let stored = String::from_utf8_lossy(&used).replace(self.root.to_str().unwrap(), "$");
        invocation.interface_witness(
            &self.context(Vec::new()),
            self.discover(invocation),
            &UsedItems::parse(&used).unwrap(),
            CacheDigest::blake3(stored.as_bytes()),
            symbols.map(numbers_to_bytes).as_deref(),
            &Rc::default(),
        )
    }

    fn witness(&self, invocation: &RustcInvocation, symbols: Option<&[u64]>) -> InterfaceWitness {
        let witness = self.try_witness(invocation, symbols).unwrap();
        // It always goes through a file.
        serde_json::from_slice(&serde_json::to_vec(&witness).unwrap()).unwrap()
    }

    fn try_interface_key(
        &self,
        invocation: &RustcInvocation,
        witness: &InterfaceWitness,
    ) -> Result<RustcAction, BypassReason> {
        let mut context = self.context(Vec::new());
        witness
            .inputs()
            .discover(&self.root, &self.mappings(), &NoFileDigestCache)?
            .apply_to(&mut context)?;
        invocation.interface_action(context, witness, None, &Rc::default())
    }

    fn interface_key(
        &self,
        invocation: &RustcInvocation,
        witness: &InterfaceWitness,
    ) -> CacheDigest {
        self.try_interface_key(invocation, witness).unwrap().digest
    }
}

fn used_bytes(crates: &[(PathBuf, &[u64])]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (index, (path, keys)) in crates.iter().enumerate() {
        bytes
            .extend(format!("{:016x} {} {}\n", index + 1, keys.len(), path.display()).into_bytes());
    }
    bytes.push(b'\n');
    for (_, keys) in crates {
        bytes.extend(numbers_to_bytes(keys));
    }
    bytes
}

const SIGNATURE: u64 = 0x10;
const PRIVATE: u64 = 0x11;
const TYPE: u64 = 0x20;
const TRAIT: u64 = 0x30;
const OTHER_TRAIT: u64 = 0x31;
const SYMBOL: u64 = 0x40;

/// `top` above `base`, of which it reads one item and links one symbol.
fn above_base() -> (Checkout, RustcInvocation, InterfaceWitness, Offers) {
    let checkout = Checkout::new();
    let offers = Offers::items(&[(SIGNATURE, 1), (PRIVATE, 2), (SYMBOL, 3)]);
    checkout.write_crate("base", "body 1", &offers);
    checkout.write_used("top", &[("base", &[0, SIGNATURE])]);
    let invocation = checkout.invocation(LIBRARY, &["base"]);
    let witness = checkout.witness(&invocation, Some(&[SYMBOL]));
    (checkout, invocation, witness, offers)
}

#[test]
fn a_changed_private_body_keeps_the_interface_key() {
    let (checkout, invocation, witness, mut offers) = above_base();
    let (exact, interface) = (
        checkout.exact_key(&invocation),
        checkout.interface_key(&invocation, &witness),
    );
    assert_ne!(exact, interface);

    // New metadata, and nothing that was read says anything else.
    offers.items[1].1 = 20;
    checkout.write_crate("base", "body 2", &offers);
    assert_ne!(checkout.exact_key(&invocation), exact);
    assert_eq!(checkout.interface_key(&invocation, &witness), interface);
}

#[test]
fn a_changed_used_item_changes_the_interface_key() {
    let (checkout, invocation, witness, offers) = above_base();
    let before = checkout.interface_key(&invocation, &witness);
    for changed in [
        Offers::items(&[(SIGNATURE, 10), (PRIVATE, 2), (SYMBOL, 3)]),
        Offers::items(&[(PRIVATE, 2), (SYMBOL, 3)]),
    ] {
        checkout.write_crate("base", "body 1", &changed);
        assert_ne!(checkout.interface_key(&invocation, &witness), before);
    }
    // Back to what was read, the result is found again.
    checkout.write_crate("base", "body 3", &offers);
    assert_eq!(checkout.interface_key(&invocation, &witness), before);
}

#[test]
fn a_crate_hash_is_part_of_the_interface_key() {
    let (checkout, invocation, witness, _) = above_base();
    let before = checkout.interface_key(&invocation, &witness);
    let rmeta = checkout.artifact("base", "rmeta");
    let mut bytes = std::fs::read(&rmeta).unwrap();
    bytes[CRATE_HASH.start] ^= 1;
    std::fs::write(rmeta, bytes).unwrap();
    assert_ne!(checkout.interface_key(&invocation, &witness), before);
}

#[test]
fn only_impls_of_known_traits_count() {
    let checkout = Checkout::new();
    let mut offers = Offers::items(&[(TYPE, 1), (TRAIT, 2), (OTHER_TRAIT, 3)]);
    checkout.write_crate("base", "", &offers);
    checkout.write_used("top", &[("base", &[TYPE, TRAIT])]);
    let invocation = checkout.invocation(LIBRARY, &["base"]);
    let witness = checkout.witness(&invocation, Some(&[]));
    let before = checkout.interface_key(&invocation, &witness);

    // `top` does not know this trait, so it cannot have looked for the impl.
    offers.impls = vec![(TYPE, OTHER_TRAIT, 4)];
    checkout.write_crate("base", "", &offers);
    assert_eq!(checkout.interface_key(&invocation, &witness), before);

    offers.impls = vec![(TYPE, TRAIT, 5), (TYPE, OTHER_TRAIT, 4)];
    checkout.write_crate("base", "", &offers);
    let with_impl = checkout.interface_key(&invocation, &witness);
    assert_ne!(with_impl, before);

    offers.impls[0].2 = 6;
    checkout.write_crate("base", "", &offers);
    assert_ne!(checkout.interface_key(&invocation, &witness), with_impl);
}

#[test]
fn a_missing_or_changed_symbol_changes_the_interface_key() {
    let (checkout, invocation, witness, _) = above_base();
    let before = checkout.interface_key(&invocation, &witness);
    for offers in [
        Offers::items(&[(SIGNATURE, 1), (PRIVATE, 2)]),
        Offers::items(&[(SIGNATURE, 1), (PRIVATE, 2), (SYMBOL, 30)]),
    ] {
        checkout.write_crate("base", "body 1", &offers);
        assert_ne!(checkout.interface_key(&invocation, &witness), before);
    }
}

#[test]
fn code_without_a_list_of_symbols_has_no_interface_key() {
    let (checkout, invocation, mut witness, _) = above_base();
    // rustc leaves it out where the code can need anything (`global_asm!`).
    assert!(checkout.try_witness(&invocation, None).is_err());
    assert!(
        invocation
            .interface_witness(
                &checkout.context(Vec::new()),
                checkout.discover(&invocation),
                &UsedItems { crates: Vec::new() },
                CacheDigest::blake3(b""),
                Some(b"not numbers"),
                &Rc::default(),
            )
            .is_err()
    );
    witness.symbols = None;
    assert!(checkout.try_interface_key(&invocation, &witness).is_err());

    // Metadata alone needs none.
    let check = checkout.invocation(CHECK, &["base"]);
    let witness = checkout.witness(&check, None);
    checkout.interface_key(&check, &witness);
}

/// `c` loads `a` only through `b`, and its metadata refers to an expansion of
/// `a` by number, which rustc lists as a key of `a`.
#[test]
fn a_crate_two_levels_below_counts_by_what_was_read_of_it() {
    const EXPANSION: u64 = 0x50;
    let checkout = Checkout::new();
    let b = Offers::items(&[(SIGNATURE, 1)]);
    let mut a = Offers::items(&[(EXPANSION, 1), (PRIVATE, 1)]);
    checkout.write_crate("a", "1", &a);
    checkout.write_crate("b", "", &b);
    checkout.write_used("b", &[("a", &[PRIVATE])]);
    checkout.write_used("top", &[("b", &[SIGNATURE]), ("a", &[EXPANSION])]);
    let invocation = checkout.invocation(LIBRARY, &["b"]);
    let witness = checkout.witness(&invocation, Some(&[]));
    let before = checkout.interface_key(&invocation, &witness);

    a.items[1].1 = 2;
    checkout.write_crate("a", "2", &a);
    assert_eq!(checkout.interface_key(&invocation, &witness), before);

    a.items[0].1 = 2;
    checkout.write_crate("a", "3", &a);
    assert_ne!(checkout.interface_key(&invocation, &witness), before);

    // A crate that is gone, or no longer says what it offers, is a miss.
    std::fs::remove_file(checkout.artifact("a", "items")).unwrap();
    assert!(checkout.try_interface_key(&invocation, &witness).is_err());
    std::fs::remove_file(checkout.artifact("a", "rmeta")).unwrap();
    assert!(checkout.try_interface_key(&invocation, &witness).is_err());
}

/// `b` can be restored by its interface key when `a` changes, and then has the
/// bytes it had. Were `b` all that the exact key of `top` named, `top` would be
/// restored from before the change.
#[test]
fn an_exact_key_names_the_crates_below_the_given_ones() {
    let checkout = Checkout::new();
    checkout.write_crate("a", "1", &Offers::items(&[(PRIVATE, 1)]));
    checkout.write_crate("b", "", &Offers::items(&[(SIGNATURE, 1)]));
    checkout.write_used("b", &[("a", &[])]);
    checkout.write_used("top", &[("b", &[SIGNATURE]), ("a", &[PRIVATE])]);
    let library = checkout.invocation(LIBRARY, &["b"]);
    // Has no list of its own, so what is below `b` is read from that of `b`.
    let program = checkout.invocation(
        &[
            "--crate-type=bin",
            "--emit=dep-info,link",
            "--target=wasm32-unknown-unknown",
        ],
        &["b"],
    );
    let before = [&library, &program].map(|invocation| checkout.exact_key(invocation));
    checkout.write_crate("a", "2", &Offers::items(&[(PRIVATE, 2)]));
    let after = [&library, &program].map(|invocation| checkout.exact_key(invocation));
    assert_ne!(before[0], after[0]);
    assert_ne!(before[1], after[1]);

    // Both artifacts of a crate: a linker reads the library.
    let outputs = program.outputs(&checkout.root).unwrap();
    assert_eq!(
        program.upstream_crates(&checkout.root, &outputs).unwrap(),
        BTreeSet::from([
            checkout.artifact("a", "rlib"),
            checkout.artifact("a", "rmeta"),
            checkout.artifact("b", "rlib"),
            checkout.artifact("b", "rmeta"),
        ])
    );
    // Without the list there is no telling what else it contains.
    std::fs::remove_file(checkout.artifact("a", "used")).unwrap();
    assert!(program.upstream_crates(&checkout.root, &outputs).is_err());
}

/// The list of `b` is from before `a` began to load `new`.
#[test]
fn crates_are_followed_through_every_list() {
    let checkout = Checkout::new();
    for name in ["new", "a", "b"] {
        checkout.write_crate(name, "", &Offers::default());
    }
    checkout.write_used("a", &[("new", &[])]);
    checkout.write_used("b", &[("a", &[])]);
    let crates = upstream_crates([checkout.artifact("b", "rlib")], true).unwrap();
    assert!(crates.contains(&checkout.artifact("new", "rmeta")));

    // Without the flag too, once a crate below was compiled with it.
    let externs = [checkout.artifact("b", "rlib")];
    assert_eq!(upstream_crates(externs.clone(), false).unwrap(), crates);
    std::fs::remove_file(checkout.artifact("b", "used")).unwrap();
    assert!(upstream_crates(externs.clone(), false).unwrap().is_empty());
    assert!(upstream_crates(externs, true).is_err());
}

#[test]
fn keys_without_the_flag_name_no_other_crates() {
    let checkout = Checkout::new();
    checkout.write_crate("base", "", &Offers::default());
    std::fs::remove_file(checkout.artifact("base", "used")).unwrap();
    let arguments = [
        "--crate-name=top",
        "--crate-type=lib",
        "--emit=dep-info,metadata,link",
        "--out-dir=target/debug/deps",
        "--extern=base=target/debug/deps/libbase-1.rmeta",
        "src/lib.rs",
    ]
    .map(OsString::from);
    let invocation = RustcInvocation::parse(&arguments).unwrap();
    let outputs = invocation.outputs(&checkout.root).unwrap();
    assert!(!invocation.hashes_interfaces());
    assert!(!invocation.has_interface_key());
    assert!(outputs.companions.is_empty());
    assert!(
        invocation
            .upstream_crates(&checkout.root, &outputs)
            .unwrap()
            .is_empty()
    );
    let mut context = checkout.context(Vec::new());
    checkout
        .discover(&invocation)
        .apply_to(&mut context)
        .unwrap();
    let action = invocation.action(context).unwrap();
    assert!(
        !String::from_utf8(action.bytes)
            .unwrap()
            .contains("interface")
    );
}

#[test]
fn only_libraries_have_an_interface_key() {
    let parse = |arguments: &[&str]| {
        let arguments = ["--crate-name=top", "-Zinterface-hash", "--out-dir=out"]
            .iter()
            .chain(arguments)
            .chain(&["src/lib.rs"])
            .map(OsString::from)
            .collect::<Vec<_>>();
        RustcInvocation::parse_with_split_dwarf(
            &arguments,
            crate::ParseOptions::caching_native_links(true),
        )
    };
    for library in [
        LIBRARY,
        CHECK,
        &["--crate-type=rlib", "--emit=metadata,dep-info,link"],
        &[
            "--crate-type=lib",
            "--crate-type=rlib",
            "--emit=dep-info,metadata",
        ],
    ] {
        assert!(parse(library).unwrap().has_interface_key(), "{library:?}");
    }
    let all = "--emit=dep-info,metadata,link";
    let check = "--emit=dep-info,metadata";
    for other in [
        &["--crate-type=bin", "--emit=dep-info,link"][..],
        &["--crate-type=bin", check],
        &["--crate-type=cdylib", "--emit=dep-info,link"],
        &["--crate-type=cdylib", check],
        &["--crate-type=staticlib", check],
        &["--crate-type=dylib", check],
        &["--crate-type=proc-macro", "--emit=dep-info,link"],
        &["--crate-type=proc-macro", check],
        &["--crate-type=lib", "--crate-type=cdylib", all],
        &["--crate-type=lib", "--crate-type=cdylib", check],
        &["--test", "--emit=dep-info,link"],
        &["--test", check],
        &["--crate-type=lib", "--test", check],
        &["--crate-type=lib", "--emit=dep-info,link"],
        &["--crate-type=lib", check, "-Zinterface-hash=no"],
    ] {
        // Whatever is not cached at all has no key of any kind.
        if let Ok(invocation) = parse(other) {
            assert!(!invocation.has_interface_key(), "{other:?}");
        }
    }

    // And neither a witness nor a key can be made for one regardless.
    let (checkout, _, witness, _) = above_base();
    let program = checkout.invocation(&["--crate-type=bin", check], &["base"]);
    assert!(checkout.try_witness(&program, Some(&[])).is_err());
    assert!(checkout.try_interface_key(&program, &witness).is_err());
}

#[test]
fn a_result_is_only_found_through_what_it_read_itself() {
    let (checkout, invocation, first, offers) = above_base();
    // Another version of `top` read more, of a crate that says the same.
    checkout.write_used("top", &[("base", &[0, SIGNATURE, PRIVATE])]);
    let second = checkout.witness(&invocation, Some(&[SYMBOL]));
    // And one that reads the same but links to something else.
    checkout.write_used("top", &[("base", &[0, SIGNATURE])]);
    let third = checkout.witness(&invocation, Some(&[SYMBOL, PRIVATE]));
    assert!(!first.is_same_reading(&second));
    assert!(!first.is_same_reading(&third));
    let keys = [&first, &second, &third]
        .map(|witness| checkout.interface_key(&invocation, witness).hash)
        .into_iter()
        .collect::<BTreeSet<_>>();
    assert_eq!(keys.len(), 3);

    // Compiled again with other contents below, it is the same reading.
    checkout.write_crate("base", "body 2", &offers);
    checkout.write_used("top", &[("base", &[0, SIGNATURE])]);
    assert!(first.is_same_reading(&checkout.witness(&invocation, Some(&[SYMBOL]))));
}

#[test]
fn a_changed_source_changes_the_interface_key() {
    let (checkout, invocation, witness, _) = above_base();
    let before = checkout.interface_key(&invocation, &witness);
    std::fs::write(checkout.root.join("src/lib.rs"), "another source").unwrap();
    assert_ne!(checkout.interface_key(&invocation, &witness), before);
}

#[test]
fn a_crate_without_items_counts_by_its_content() {
    let checkout = Checkout::new();
    let library = checkout.root.join("target/debug/deps/libderive-1.dylib");
    std::fs::write(&library, "a proc macro").unwrap();
    let arguments = [
        "--crate-name=top",
        "-Zinterface-hash",
        "-Cextra-filename=-1",
        "--crate-type=lib",
        "--emit=dep-info,metadata",
        "--out-dir=target/debug/deps",
        "--extern=derive=target/debug/deps/libderive-1.dylib",
        // Given, but never loaded.
        "--extern=unused=target/debug/deps/libunused-1.rmeta",
        "src/lib.rs",
    ]
    .map(OsString::from);
    let invocation = RustcInvocation::parse(&arguments).unwrap();
    checkout.write_crate("unused", "1", &Offers::default());
    std::fs::write(
        checkout.artifact("top", "used"),
        used_bytes(&[(library.clone(), &[7])]),
    )
    .unwrap();
    let witness = checkout.witness(&invocation, None);
    let before = checkout.interface_key(&invocation, &witness);

    checkout.write_crate("unused", "2", &Offers::items(&[(1, 1)]));
    assert_eq!(checkout.interface_key(&invocation, &witness), before);
    std::fs::write(&library, "another proc macro").unwrap();
    assert_ne!(checkout.interface_key(&invocation, &witness), before);
}

#[test]
fn the_same_reading_has_the_same_key_in_another_checkout() {
    let (here, invocation, witness, offers) = above_base();
    let there = Checkout::new();
    there.write_crate("base", "body of another checkout", &offers);
    assert_eq!(
        there.interface_key(&there.invocation(LIBRARY, &["base"]), &witness),
        here.interface_key(&invocation, &witness)
    );
}

#[test]
fn crates_of_the_toolchain_are_left_to_the_compilers_identity() {
    let std = Path::new("/opt/toolchain/lib/rustlib/aarch64-apple-darwin/lib/libstd-1.rlib");
    assert!(is_toolchain_crate(std));
    for other in [
        "/work/target/debug/deps/libstd-1.rlib",
        "/work/lib/rustlib/target/deps/libstd-1.rlib",
        "libstd-1.rlib",
    ] {
        assert!(!is_toolchain_crate(Path::new(other)), "{other}");
    }

    let checkout = Checkout::new();
    std::fs::write(
        checkout.artifact("top", "used"),
        used_bytes(&[(std.to_path_buf(), &[1, 2, 3])]),
    )
    .unwrap();
    let invocation = checkout.invocation(CHECK, &[]);
    let witness = checkout.witness(&invocation, None);
    assert_eq!(witness.crates[0].path, "libstd-1.rlib");
    assert!(witness.crates[0].keys.is_empty());
    checkout.interface_key(&invocation, &witness);
}

#[test]
fn damaged_lists_are_refused() {
    let items = Offers {
        items: vec![(1, 2), (3, 4)],
        impls: vec![(1, 3, 5)],
    };
    let bytes = items.bytes();
    let parsed = Items::parse(&bytes).unwrap();
    assert_eq!(parsed.hashes, BTreeMap::from([(1, 2), (3, 4)]));
    assert_eq!(parsed.impls, BTreeMap::from([((1, 3), 5)]));
    for damaged in [
        &bytes[..bytes.len() - 1],
        &bytes[..bytes.len() - 8],
        &bytes[..24],
        &bytes[..8],
        b"",
    ] {
        assert_eq!(Items::parse(damaged), None, "{} bytes", damaged.len());
    }
    // A count that no file can hold.
    assert_eq!(Items::parse(&numbers_to_bytes(&[0, u64::MAX])), None);

    let path = if cfg!(windows) {
        r"C:\a b.rmeta"
    } else {
        "/a b.rmeta"
    };
    let used = used_bytes(&[(path.into(), &[4, 5])]);
    let parsed = UsedItems::parse(&used).unwrap();
    assert_eq!(parsed.crates[0].path, Path::new(path));
    assert_eq!(parsed.crates[0].keys, BTreeSet::from([4, 5]));
    assert_eq!(
        &used[UsedItems::text_len(&used)..],
        numbers_to_bytes(&[4, 5])
    );
    for damaged in [
        &used[..used.len() - 8],
        &used[..used.len() - 1],
        &used[..10],
        [&used[..], &[0; 8]].concat().as_slice(),
        b"",
        b"x 0 /a\n\n",
        b"01 0 relative\n\n",
    ] {
        assert_eq!(UsedItems::parse(damaged), None, "{} bytes", damaged.len());
    }
    let none = UsedItems::parse(b"\n").unwrap();
    assert!(none.crates.is_empty());
    assert_eq!(UsedItems::text_len(b"\n"), 1);
}

#[test]
fn the_flags_of_rustc_vrcode_are_keyed() {
    let checkout = Checkout::new();
    let digest = |flags: &[&str]| {
        let arguments = ["--crate-type=lib", "--emit=metadata,dep-info"]
            .iter()
            .chain(flags)
            .chain(&["src/lib.rs"])
            .map(OsString::from)
            .collect::<Vec<_>>();
        RustcInvocation::parse(&arguments)
            .and_then(|invocation| invocation.invocation_digest(&checkout.context(Vec::new())))
    };
    let mut seen = BTreeSet::from([digest(&[]).unwrap().hash]);
    for flag in ["interface-hash", "stable-impl-numbers"] {
        let attached = format!("-Z{flag}");
        let one = digest(&[&attached]).unwrap();
        assert_eq!(one, digest(&["-Z", flag]).unwrap());
        assert!(seen.insert(one.hash), "{flag}");
        assert!(seen.insert(digest(&[&format!("{attached}=no")]).unwrap().hash));
        for wrong in ["=", "=maybe"] {
            assert!(digest(&[&format!("{attached}{wrong}")]).is_err());
        }
    }
}

#[test]
fn a_flagged_library_can_write_three_lists() {
    let checkout = Checkout::new();
    let companions = |kind: &[&str]| {
        checkout
            .invocation(kind, &[])
            .outputs(&checkout.root)
            .unwrap()
            .companions
    };
    let lists = ["items", "symbols", "used"].map(|list| checkout.artifact("top", list));
    assert_eq!(companions(LIBRARY), lists);
    assert_eq!(companions(CHECK), lists);
    assert_eq!(
        companions(&["--crate-type=bin", "--emit=dep-info,metadata"]),
        lists
    );
    let outputs = checkout
        .invocation(LIBRARY, &[])
        .outputs(&checkout.root)
        .unwrap();
    assert_eq!(outputs.companion("used"), Some(lists[2].as_path()));
    assert!(outputs.is_companion(&lists[0]));
    assert!(outputs.files.iter().all(|file| !outputs.is_companion(file)));
}

/// The first line of `rustc -vV` is all in which rustc-vrcode differs from the
/// official nightly, so it has to keep their results apart.
#[test]
fn the_compilers_version_line_is_part_of_both_keys() {
    let (checkout, invocation, witness, _) = above_base();
    let keys = |version: &str| {
        let mut context = checkout.context(Vec::new());
        context.compiler.rustc_version = version.into();
        checkout
            .discover(&invocation)
            .apply_to(&mut context)
            .unwrap();
        let exact = invocation.action(context.clone()).unwrap();
        let interface = invocation
            .interface_action(context, &witness, None, &Rc::default())
            .unwrap();
        [exact.digest, interface.digest]
    };
    let nightly = keys("rustc 1.103.0-nightly (abc 2026-09-30)");
    let vrcode = keys("rustc 1.103.0-nightly (abc 2026-09-30) (rustc-vrcode-b0637253)");
    assert_ne!(nightly[0], vrcode[0]);
    assert_ne!(nightly[1], vrcode[1]);
}
