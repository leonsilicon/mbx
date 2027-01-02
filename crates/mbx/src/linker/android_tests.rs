use super::*;

const TOOLCHAIN: &str = "toolchains/llvm/prebuilt/darwin-x86_64";
const COMPILER: &str = "bin/aarch64-linux-android34-clang";
const TARGET: &str = "aarch64-linux-android";

/// An NDK, whose toolchain folder has one file of each kind that a link reads.
struct Ndk(tempfile::TempDir);

impl Ndk {
    fn path(&self) -> PathBuf {
        self.0.path().join(TOOLCHAIN)
    }
}

fn toolchain() -> Ndk {
    let root = Ndk(tempfile::tempdir().unwrap());
    for file in [
        COMPILER,
        "bin/clang",
        "bin/ld.lld",
        "bin/llvm-strip",
        "lib/libc++.dylib",
        "lib/clang/19/include/stddef.h",
        "lib/clang/19/lib/linux/libclang_rt.builtins-aarch64-android.a",
        "lib/clang/19/lib/linux/aarch64/libunwind.a",
        "sysroot/usr/lib/aarch64-linux-android/libc++_static.a",
        "sysroot/usr/lib/aarch64-linux-android/34/libc.so",
        "sysroot/usr/lib/x86_64-linux-android/34/libc.so",
    ] {
        write(&root.path(), file, file);
    }
    root
}

fn write(root: &Path, file: &str, contents: &str) {
    let path = root.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn identity(toolchain: &Path) -> Result<LinkerIdentity> {
    Linker::read(&toolchain.join(COMPILER), TARGET)?.identity()
}

#[test]
fn the_same_ndk_has_one_identity_in_every_folder() {
    let (one, two) = (toolchain(), toolchain());
    assert_eq!(
        identity(&one.path()).unwrap(),
        identity(&two.path()).unwrap()
    );
}

#[test]
fn whatever_a_link_reads_changes_the_identity() {
    let root = toolchain();
    let before = identity(&root.path()).unwrap();
    for file in [
        COMPILER,
        "bin/clang",
        "bin/ld.lld",
        "lib/libc++.dylib",
        "lib/clang/19/lib/linux/aarch64/libunwind.a",
        "sysroot/usr/lib/aarch64-linux-android/34/libc.so",
        // One that wasn't there, which the linker would find first.
        "sysroot/usr/lib/aarch64-linux-android/34/libc++_static.a",
    ] {
        write(&root.path(), file, "another");
        assert_ne!(identity(&root.path()).unwrap(), before, "{file}");
        write(&root.path(), file, file);
    }
    std::fs::remove_file(
        root.path()
            .join("sysroot/usr/lib/aarch64-linux-android/34/libc++_static.a"),
    )
    .unwrap();
    // No link for this target reads these.
    write(&root.path(), "bin/llvm-strip", "another");
    write(&root.path(), "lib/clang/19/include/stddef.h", "another");
    write(
        &root.path(),
        "sysroot/usr/lib/x86_64-linux-android/34/libc.so",
        "another",
    );
    assert_eq!(identity(&root.path()).unwrap(), before);
}

#[test]
fn an_ndk_that_cannot_be_described_is_refused() {
    let configured = toolchain();
    write(&configured.path(), "bin/clang.cfg", "-Wl,-T,script");
    assert!(identity(&configured.path()).is_err());

    let broken = toolchain();
    std::fs::remove_dir_all(broken.path().join("lib/clang/19/lib")).unwrap();
    assert!(identity(&broken.path()).is_err());

    #[cfg(unix)]
    {
        let linked = toolchain();
        std::os::unix::fs::symlink(
            "/usr",
            linked
                .path()
                .join("sysroot/usr/lib/aarch64-linux-android/more"),
        )
        .unwrap();
        assert!(identity(&linked.path()).is_err());
    }
}

/// A script that starts the NDK's compiler with another LLD, and its description.
fn script(ndk: &Ndk, text: &str) -> PathBuf {
    let folder = ndk.0.path().join("linker");
    write(&folder, "ld.lld", "another LLD");
    write(
        &folder,
        "quest-clang",
        &format!("exec '{}'", ndk.path().join(COMPILER).display()),
    );
    let description = serde_json::json!({
        "compiler": ndk.path().join(COMPILER),
        "text": text,
        "files": { "lld": folder.join("ld.lld") },
    });
    write(&folder, "quest-clang.mbx.json", &description.to_string());
    folder.join("quest-clang")
}

#[test]
fn a_script_around_the_compiler_is_what_its_description_says() {
    let of = |linker: &Path| Linker::read(linker, TARGET)?.identity();
    let (one, two) = (toolchain(), toolchain());
    let linker = script(&one, "exec ${compiler} -B${lld}");
    let before = of(&linker).unwrap();
    // The scripts themselves have different paths in them.
    assert_eq!(
        of(&script(&two, "exec ${compiler} -B${lld}")).unwrap(),
        before
    );
    assert_ne!(before, identity(&one.path()).unwrap());
    assert_ne!(of(&script(&two, "exec ${compiler}")).unwrap(), before);

    write(linker.parent().unwrap(), "ld.lld", "a newer LLD");
    assert_ne!(of(&linker).unwrap(), before);
    write(linker.parent().unwrap(), "ld.lld", "another LLD");
    write(&one.path(), "bin/clang", "another");
    assert_ne!(of(&linker).unwrap(), before);

    std::fs::remove_file(linker.with_file_name("quest-clang.mbx.json")).unwrap();
    assert!(of(&linker).is_err());
}

#[test]
fn a_description_has_to_name_an_ndk_for_the_target() {
    let ndk = toolchain();
    let linker = script(&ndk, "");
    assert!(Linker::read(&linker, TARGET).is_ok());
    assert!(Linker::read(&linker, "x86_64-linux-android").is_err());
    for description in [
        serde_json::json!({ "compiler": "/usr/bin/clang", "text": "", "files": {} }),
        serde_json::json!({ "compiler": ndk.path().join(COMPILER), "text": "", "files": { "lld": "ld.lld" } }),
        serde_json::json!({ "compiler": ndk.path().join(COMPILER), "text": "", "files": {}, "more": "" }),
    ] {
        let file = linker.with_file_name("quest-clang.mbx.json");
        std::fs::write(file, description.to_string()).unwrap();
        assert!(Linker::read(&linker, TARGET).is_err(), "{description}");
    }
}
