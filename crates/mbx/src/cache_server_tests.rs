//! What a build on another machine reads, through the client that it uses.

use super::*;
use mbx_cache_core::{
    ActionPrediction, CacheDirectory, CacheFileNode, RemoteCacheClient, RemoteCacheConfig,
    TaskActionManifest, write_task_manifest,
};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

struct Served {
    store: tempfile::TempDir,
    client: RemoteCacheClient,
    address: SocketAddr,
}

async fn served() -> Served {
    let store = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(accept(listener, store.path().to_path_buf()));
    let client = RemoteCacheClient::new(RemoteCacheConfig {
        base_url: format!("http://{address}").parse().unwrap(),
        namespace: "test".into(),
        token: None,
        token_file: None,
        oidc_audience: None,
        connect_timeout: Duration::from_secs(5),
        read_timeout: Duration::from_secs(30),
        download_timeout: Duration::from_secs(30),
        retries: 0,
    })
    .unwrap();
    Served {
        store,
        client,
        address,
    }
}

fn stored(store: &Path, bytes: &[u8]) -> CacheDigest {
    let digest = CacheDigest::blake3(bytes);
    LocalCas::new(store).store_bytes(&digest, bytes).unwrap();
    digest
}

fn stored_result(store: &Path, name: &str, output: &[u8]) -> RemoteActionResult {
    let output = stored(store, output);
    let directory = CacheDirectory {
        directories: vec![],
        files: vec![CacheFileNode {
            name: "libdemo.rlib".into(),
            digest: output,
            executable: false,
            mode: 0o644,
        }],
        symlinks: vec![],
        version: 1,
    };
    let result = RemoteActionResult {
        action: stored(store, name.as_bytes()),
        metadata: None,
        output_root: Some(stored(store, &canonical_json(&directory).unwrap())),
        version: 1,
    };
    LocalActionCache::new(store).store(&result).unwrap();
    result
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_reads_results_and_their_files() {
    let served = served().await;
    let store = served.store.path();
    let first = stored_result(store, "first", &b"compiled ".repeat(100_000));
    let second = stored_result(store, "second", b"small");
    let absent = CacheDigest::blake3(b"never compiled");

    served.client.check_connection().await.unwrap();
    assert_eq!(
        served
            .client
            .get_action_result(&first.action)
            .await
            .unwrap(),
        Some(first.clone())
    );
    assert_eq!(
        served.client.get_action_result(&absent).await.unwrap(),
        None
    );

    let mut found = served
        .client
        .get_action_results(&[first.action.clone(), absent, second.action.clone()])
        .await
        .unwrap()
        .expect("batches are advertised");
    found.sort_by(|left, right| left.action.cmp(&right.action));
    let mut expected = vec![first.clone(), second];
    expected.sort_by(|left, right| left.action.cmp(&right.action));
    assert_eq!(found, expected);

    let root = first.output_root.unwrap();
    let directory: CacheDirectory = serde_json::from_slice(
        &served
            .client
            .get_blob(&root, BLOB_MEDIA_TYPE)
            .await
            .unwrap(),
    )
    .unwrap();
    let file = served
        .client
        .get_blob_file(&directory.files[0].digest, store)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(file.path()).unwrap(),
        b"compiled ".repeat(100_000)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pack_holds_what_the_store_has() {
    let served = served().await;
    let store = served.store.path();
    let staging = tempfile::tempdir().unwrap();
    let large = stored(store, &b"0123456789".repeat(300_000));
    let empty = stored(store, b"");
    let absent = CacheDigest::blake3(b"collected");

    let pack = served
        .client
        .get_blob_pack(&[large.clone(), empty.clone(), absent], staging.path())
        .await
        .unwrap()
        .expect("packs are advertised");
    let blobs: HashMap<_, _> = pack.blobs.iter().cloned().collect();
    assert_eq!(blobs.len(), 2);
    assert_eq!(
        std::fs::read(&blobs[&large]).unwrap(),
        b"0123456789".repeat(300_000)
    );
    assert_eq!(std::fs::read(&blobs[&empty]).unwrap(), b"");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_object_cut_short_is_missing() {
    let served = served().await;
    let digest = stored(served.store.path(), b"whole");
    let path = LocalCas::new(served.store.path())
        .path_for(&digest)
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, b"who").unwrap();
    assert!(
        served
            .client
            .get_blob(&digest, BLOB_MEDIA_TYPE)
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_reads_the_prediction_of_one_unit() {
    let served = served().await;
    let prediction = ActionPrediction {
        invocation: CacheDigest::blake3(b"unit"),
        action: CacheDigest::blake3(b"action"),
        adapter: "rustc".into(),
        payload: format!(r#"{{"inputs":"{}"}}"#, "x".repeat(10_000)),
    };
    let read = async || {
        served
            .client
            .get_action_prediction(&prediction.invocation)
            .await
            .unwrap()
    };
    assert_eq!(read().await, None);
    write_task_manifest(
        served.store.path(),
        &TaskActionManifest {
            version: 1,
            task: CacheDigest::blake3(b"task").hash,
            predictions: vec![prediction.clone()],
        },
    )
    .unwrap();
    assert_eq!(read().await, Some(prediction.clone()));
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_can_be_written_or_read_outside_the_store() {
    let served = served().await;
    let result = stored_result(served.store.path(), "kept", b"kept");
    let digest = &result.action;
    let http = reqwest::Client::new();
    let base = format!("http://{}/v1", served.address);
    let blob = format!("{base}/blobs/blake3/{}/{}", digest.hash, digest.size);
    for request in [
        http.put(&blob).body("changed"),
        http.delete(&blob),
        http.put(format!("{base}/action-results/blake3/{}/4", digest.hash)),
    ] {
        assert_eq!(request.send().await.unwrap().status(), 405);
    }
    assert_eq!(http.get(&blob).send().await.unwrap().status(), 200);
    for path in [
        "blobs/blake3/..%2F..%2Fsecret/4",
        "blobs/blake3/short/4",
        "blobs/md5/00/4",
    ] {
        let status = http
            .get(format!("{base}/{path}"))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, 400, "{path}");
    }
    let refused = http
        .post(format!("{base}/blobs:pack"))
        .body("not digests")
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 400);
}
