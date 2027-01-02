use super::*;

fn found(arguments: &[&str], directory: &Path) -> Vec<String> {
    let arguments = arguments.iter().map(OsStr::new).collect::<Vec<_>>();
    libraries(&arguments, directory)
        .into_iter()
        .map(|path| {
            path.strip_prefix(directory)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect()
}

fn store(directory: &Path, names: &[&str]) {
    for name in names {
        let path = directory.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"library").unwrap();
    }
}

#[test]
fn a_linked_crate_names_its_externs_and_what_is_below_them() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path();
    store(
        directory,
        &["a/liba.rlib", "a/liba.rmeta", "b/libb.rlib", "c/libc.so"],
    );
    let inputs = [
        "--extern",
        "a=a/liba.rlib",
        "--extern=noprelude:m=m/libm.rmeta",
        "-L",
        "dependency=a",
        "-Ldependency=b",
        "-L",
        "native=c",
        "-L",
        "dependency=missing",
    ];
    for links in [
        &["--crate-type", "cdylib", "--emit=dep-info,link"][..],
        &["--crate-type=staticlib", "--emit=link=out.a"],
        &["--crate-type", "lib,bin", "--emit", "link"],
        &["--test", "--emit=dep-info,link"],
        &["--emit=link"],
    ] {
        assert_eq!(
            found(&[links, &inputs].concat(), directory),
            ["a/liba.rlib", "b/libb.rlib"],
            "{links:?}"
        );
    }
    for links_nothing in [
        &["--crate-type", "lib", "--emit=dep-info,metadata,link"][..],
        &["--crate-type", "bin", "--emit=dep-info,metadata"],
        &["--print", "cfg"],
    ] {
        assert!(
            found(&[links_nothing, &inputs].concat(), directory).is_empty(),
            "{links_nothing:?}"
        );
    }
}

#[test]
fn a_directory_that_all_crates_share_is_not_read_whole() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path();
    let names = (0..=MAX_LIBRARIES)
        .map(|index| format!("deps/lib{index}.rlib"))
        .collect::<Vec<_>>();
    store(
        directory,
        &names.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    assert_eq!(
        found(
            &[
                "--crate-type=bin",
                "--emit=link",
                "--extern",
                "x=deps/lib0.rlib",
                "-Ldependency=deps",
            ],
            directory
        ),
        ["deps/lib0.rlib"]
    );
}

#[cfg(target_os = "macos")]
#[test]
fn a_file_that_was_just_written_is_in_memory() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("lib.rlib");
    std::fs::write(&path, vec![1u8; 3 << 20]).unwrap();
    std::fs::read(&path).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    assert!(macos::is_in_memory(&file, 3 << 20));
}
