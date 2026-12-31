//! Builds that read what another machine compiled, from its `mbx cache serve`.

use super::*;

/// `mbx cache serve` of a store, stopped with the test.
struct Server {
    child: std::process::Child,
    url: String,
}

impl Server {
    fn start(store: &Path) -> Self {
        use std::io::BufRead as _;
        let mut child = mbx_command()
            .args(["cache", "serve", "--listen", "127.0.0.1:0"])
            .env("MBX_CACHE_DIR", store)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let url = line.trim().rsplit(' ').next().unwrap().to_owned();
        assert!(url.starts_with("http://127.0.0.1:"), "{line}");
        Self { child, url }
    }

    fn settings(&self) -> [(&str, &str); 3] {
        [
            ("MBX_REMOTE_URL", self.url.as_str()),
            ("MBX_REMOTE_NAMESPACE", "test"),
            ("MBX_REMOTE_MODE", "read-only"),
        ]
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// How often the build ran the compiler, whatever for.
fn compiled(stats: &serde_json::Value) -> u64 {
    stats["compiler"]
        .as_object()
        .into_iter()
        .flat_map(|kinds| kinds.values())
        .filter_map(|kind| kind["invocations"].as_u64())
        .sum()
}

fn gain_a_file(project: &Path) {
    std::fs::write(
        project.join("src/lib.rs"),
        "mod extra;\npub fn double(value: u32) -> u32 {\n    extra::twice(value)\n}\n",
    )
    .unwrap();
    std::fs::write(
        project.join("src/extra.rs"),
        "pub fn twice(value: u32) -> u32 {\n    value * 2\n}\n",
    )
    .unwrap();
}

#[test]
fn a_build_compiles_nothing_that_the_served_store_has() {
    let served = tempfile::tempdir().unwrap();
    let own = tempfile::tempdir().unwrap();
    let there = tempfile::tempdir().unwrap();
    let here = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_dependent_project(there.path());
    write_dependent_project(here.path());
    let first = build(
        there.path(),
        served.path(),
        &reports.path().join("there.json"),
    );
    assert_eq!(compiled(&first), 2, "{first}");

    let server = Server::start(served.path());
    let (stats, stderr) = build_with(
        here.path(),
        own.path(),
        &reports.path().join("here.json"),
        &server.settings(),
    );
    assert_eq!(compiled(&stats), 0, "{stats}\n{stderr}");
    assert!(count(&stats, "hits") > 0, "{stats}");

    // What was read once is here from then on.
    drop(server);
    wipe_target(here.path());
    let stats = build(
        here.path(),
        own.path(),
        &reports.path().join("offline.json"),
    );
    assert_eq!(compiled(&stats), 0, "{stats}");
}

/// This checkout compiled the crate before it gained a file, so what it knows
/// of the crate's inputs leads to no result, with its target and without it.
#[test]
fn a_crate_that_gained_a_file_elsewhere_is_not_compiled_here() {
    let served = tempfile::tempdir().unwrap();
    let own = tempfile::tempdir().unwrap();
    let there = tempfile::tempdir().unwrap();
    let here = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(there.path());
    write_project(here.path());
    build(here.path(), own.path(), &reports.path().join("before.json"));
    gain_a_file(there.path());
    build(
        there.path(),
        served.path(),
        &reports.path().join("there.json"),
    );

    let server = Server::start(served.path());
    gain_a_file(here.path());
    let (stats, stderr) = build_with(
        here.path(),
        own.path(),
        &reports.path().join("here.json"),
        &server.settings(),
    );
    assert_eq!(compiled(&stats), 0, "{stats}\n{stderr}");
    assert_eq!(count(&stats, "hits"), 1, "{stats}");
}

#[test]
fn a_build_goes_on_without_the_server() {
    let own = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    let mut server = Server::start(own.path());
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    let (stats, _) = build_with(
        project.path(),
        own.path(),
        &reports.path().join("alone.json"),
        &server.settings(),
    );
    assert_eq!(compiled(&stats), 1, "{stats}");
}
