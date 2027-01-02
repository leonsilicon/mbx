//! `mbx cache serve`: this machine's store as a read-only remote cache.
//!
//! The reference server keeps a second copy of every object and needs a
//! database. This one answers from the store that the machine's own builds
//! fill, so whatever they compile is available to other machines at once and
//! is on the disk only once. Results get here only by being compiled here:
//! every write is refused, and there is no authentication, so it belongs on a
//! private network.
//!
//! It has no manifests. A manifest names the results of many past states of the
//! code, and a client would download all of them before it knows which it
//! needs. Instead it asks for the prediction of each unit that it is about to
//! compile, and gets the newest, from a build that is still running if need be.
//!
//! A machine that waits for this one's build can ask which results are new, and
//! download them while the build runs.
//!
//! Objects are not verified before they are sent, because every client checks
//! what it receives against its digest. An object that was collected between
//! a client's requests is a miss like any other.

use eyre::{Context as _, Result, bail};
use hyper::body::{Body, Bytes, Frame, Incoming};
use hyper::header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE};
use hyper::{Method, Request, Response, StatusCode};
use mbx_cache_core::{
    ACTION_PREDICTION_MEDIA_TYPE, ACTION_RESULT_BATCH_MEDIA_TYPE, ACTION_RESULT_MEDIA_TYPE,
    BLOB_MEDIA_TYPE, BLOB_PACK_MAGIC, BLOB_PACK_MEDIA_TYPE, CacheDigest, Capabilities,
    CapabilityFeatures, CapabilityLimits, CapabilityProtocol, DigestAlgorithm, LocalActionCache,
    LocalCas, PROTOCOL_HEADER, PROTOCOL_VERSION, RemoteActionResult, StorePredictions,
    canonical_json,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::convert::Infallible;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};
use tokio::sync::mpsc;

/// Digests that one request may name. The client asks for no more than this.
const MAX_BATCH_ITEMS: usize = 2 * 1024;
/// Payload bytes that a client asks for in one pack.
const MAX_PACK_BYTES: u64 = 256 * 1024 * 1024;
/// A list of `MAX_BATCH_ITEMS` digests takes a fifth of this.
const MAX_REQUEST_BYTES: usize = 2 * 1024 * 1024;
/// Fast enough to keep up with a gigabit link on one core.
const COMPRESSION_LEVEL: i32 = 1;
/// Smaller objects gain less than the frame costs.
const MIN_COMPRESSED_BYTES: u64 = 512;
const CHUNK_BYTES: usize = 128 * 1024;

#[derive(Deserialize)]
struct DigestList {
    digests: Vec<CacheDigest>,
}

#[derive(Serialize)]
struct ActionResultBatch {
    results: Vec<RemoteActionResult>,
}

struct Server {
    cas: LocalCas,
    actions: LocalActionCache,
    predictions: StorePredictions,
}

enum ServedBody {
    Whole(Option<Bytes>),
    Stream(mpsc::Receiver<io::Result<Bytes>>),
}

impl Body for ServedBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        match self.get_mut() {
            Self::Whole(bytes) => Poll::Ready(bytes.take().map(|bytes| Ok(Frame::data(bytes)))),
            Self::Stream(chunks) => chunks
                .poll_recv(context)
                .map(|chunk| chunk.map(|bytes| bytes.map(Frame::data))),
        }
    }
}

/// Hands what a blocking thread writes to the connection.
struct ChunkWriter(mpsc::Sender<io::Result<Bytes>>);

impl Write for ChunkWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .blocking_send(Ok(Bytes::copy_from_slice(bytes)))
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Serve the store at `store` on `address` until the process is stopped.
pub(crate) async fn serve(store: PathBuf, address: SocketAddr) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .wrap_err_with(|| format!("failed to listen on {address}"))?;
    println!(
        "serving {} on http://{}",
        store.display(),
        listener.local_addr()?
    );
    accept(listener, store).await
}

async fn accept(listener: tokio::net::TcpListener, store: PathBuf) -> Result<()> {
    let server = Arc::new(Server::new(store));
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(error) => {
                // Such as too many open files, which passes.
                log::warn!("a connection was not accepted: {error}");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |request| {
                let server = Arc::clone(&server);
                async move { Ok::<_, Infallible>(server.answer(request).await) }
            });
            if let Err(error) = hyper::server::conn::http1::Builder::new()
                .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                .await
            {
                log::debug!("a connection ended early: {error}");
            }
        });
    }
}

fn respond(status: StatusCode, media_type: &str, bytes: impl Into<Bytes>) -> Response<ServedBody> {
    let bytes = bytes.into();
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, media_type)
        .header(CONTENT_LENGTH, bytes.len())
        .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
        .body(ServedBody::Whole(Some(bytes)))
        .expect("the headers are valid")
}

fn plain(status: StatusCode, message: &str) -> Response<ServedBody> {
    respond(status, "text/plain", message.to_owned())
}

fn takes_zstd(request: &Request<Incoming>) -> bool {
    request
        .headers()
        .get_all(ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|coding| {
            coding
                .split(';')
                .next()
                .is_some_and(|name| name.trim() == "zstd")
        })
}

/// Read a request's body, or refuse one that no client of ours sends.
async fn read_body(mut body: Incoming) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(frame) =
        std::future::poll_fn(|context| Pin::new(&mut body).poll_frame(context)).await
    {
        if let Ok(data) = frame?.into_data() {
            if bytes.len() + data.len() > MAX_REQUEST_BYTES {
                bail!("the request is too large");
            }
            bytes.extend_from_slice(&data);
        }
    }
    Ok(bytes)
}

fn parse_digests(bytes: &[u8]) -> Result<BTreeSet<CacheDigest>> {
    let list: DigestList = serde_json::from_slice(bytes)?;
    if list.digests.len() > MAX_BATCH_ITEMS {
        bail!("the request names more than {MAX_BATCH_ITEMS} digests");
    }
    for digest in &list.digests {
        digest.validate()?;
    }
    Ok(list.digests.into_iter().collect())
}

/// `<algorithm>/<hash>/<size>`, validated, so that no path leaves the store.
fn parse_digest(path: &str) -> Option<CacheDigest> {
    let mut parts = path.split('/');
    let digest = CacheDigest {
        algorithm: parts.next()?.to_owned(),
        hash: parts.next()?.to_owned(),
        size: parts.next()?.parse().ok()?,
    };
    (parts.next().is_none() && digest.validate().is_ok()).then_some(digest)
}

/// Run `write` on a blocking thread and send what it writes, compressed if the
/// client takes that. An error after the first byte breaks the connection off,
/// which a client can't mistake for the end.
fn stream(
    media_type: &str,
    length: Option<u64>,
    compressed: bool,
    write: impl FnOnce(&mut dyn Write) -> io::Result<()> + Send + 'static,
) -> Response<ServedBody> {
    let (sender, receiver) = mpsc::channel(8);
    tokio::task::spawn_blocking(move || {
        let mut chunks = io::BufWriter::with_capacity(CHUNK_BYTES, ChunkWriter(sender.clone()));
        let result = if compressed {
            zstd::Encoder::new(&mut chunks, COMPRESSION_LEVEL).and_then(|mut encoder| {
                write(&mut encoder)?;
                encoder.finish().map(|_| ())
            })
        } else {
            write(&mut chunks)
        }
        .and_then(|()| chunks.flush());
        // Dropped without its buffer, which would block on a client that is gone.
        let _ = chunks.into_parts();
        if let Err(error) = result
            && error.kind() != io::ErrorKind::BrokenPipe
        {
            log::warn!("a response was broken off: {error}");
            let _ = sender.blocking_send(Err(error));
        }
    });
    let mut response = Response::builder()
        .header(CONTENT_TYPE, media_type)
        .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string());
    if compressed {
        response = response.header(CONTENT_ENCODING, "zstd");
    } else if let Some(length) = length {
        response = response.header(CONTENT_LENGTH, length);
    }
    response
        .body(ServedBody::Stream(receiver))
        .expect("the headers are valid")
}

/// Copy the `size` bytes of an object, which its frame has already announced.
fn copy_object(file: File, size: u64, to: &mut dyn Write) -> io::Result<()> {
    let copied = io::copy(&mut file.take(size), to)?;
    if copied == size {
        Ok(())
    } else {
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}

impl Server {
    fn new(store: PathBuf) -> Self {
        Self {
            cas: LocalCas::new(store.clone()),
            actions: LocalActionCache::new(store.clone()),
            predictions: StorePredictions::new(&store),
        }
    }

    async fn answer(self: Arc<Self>, request: Request<Incoming>) -> Response<ServedBody> {
        let compressed = takes_zstd(&request);
        let (parts, body) = request.into_parts();
        let Some(path) = parts
            .uri
            .path()
            .strip_prefix(&format!("/v{PROTOCOL_VERSION}/"))
            .map(str::to_owned)
        else {
            return plain(StatusCode::NOT_FOUND, "not an address of this cache");
        };
        let asked = match parts.method {
            Method::GET => None,
            Method::POST => match read_body(body).await {
                Ok(bytes) => Some(bytes),
                Err(error) => return plain(StatusCode::BAD_REQUEST, &error.to_string()),
            },
            _ => {
                return plain(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "this cache is read-only: only its own machine adds to it",
                );
            }
        };
        let answered = tokio::task::spawn_blocking(move || match asked {
            None => self.get(&path, parts.uri.query(), compressed),
            Some(body) => self.post(&path, &body, compressed),
        })
        .await;
        match answered {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                log::warn!("a request failed: {error:#}");
                plain(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string())
            }
            Err(error) => plain(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
        }
    }

    fn get(
        &self,
        path: &str,
        query: Option<&str>,
        compressed: bool,
    ) -> Result<Response<ServedBody>> {
        if path == "capabilities" {
            return Ok(respond(
                StatusCode::OK,
                "application/json",
                serde_json::to_vec(&capabilities())?,
            ));
        }
        if path == "recent-actions" {
            // An age, because the clocks of two machines differ.
            let Some(since) = query
                .and_then(|query| query.strip_prefix("seconds="))
                .and_then(|seconds| seconds.parse().ok())
                .and_then(|seconds| SystemTime::now().checked_sub(Duration::from_secs(seconds)))
            else {
                return Ok(plain(StatusCode::BAD_REQUEST, "say how many seconds"));
            };
            let bytes = serde_json::to_vec(&self.predictions.recent(since))?;
            return Ok(stream(
                "application/json",
                Some(bytes.len() as u64),
                compressed && bytes.len() as u64 >= MIN_COMPRESSED_BYTES,
                move |to| to.write_all(&bytes),
            ));
        }
        let missing = || plain(StatusCode::NOT_FOUND, "not in this cache");
        let Some((kind, digest)) = path.split_once('/') else {
            return Ok(missing());
        };
        let Some(digest) = parse_digest(digest) else {
            return Ok(plain(StatusCode::BAD_REQUEST, "not a digest"));
        };
        Ok(match kind {
            "action-results" => match self.result(&digest) {
                Some(result) => respond(
                    StatusCode::OK,
                    ACTION_RESULT_MEDIA_TYPE,
                    canonical_json(&result)?,
                ),
                None => missing(),
            },
            "blobs" => match self.open(&digest) {
                Some(file) => stream(
                    BLOB_MEDIA_TYPE,
                    Some(digest.size),
                    compressed && digest.size >= MIN_COMPRESSED_BYTES,
                    move |to| copy_object(file, digest.size, to),
                ),
                None => missing(),
            },
            "action-predictions" => match self.predictions.find(&digest) {
                Some(prediction) => {
                    let bytes = serde_json::to_vec(&prediction)?;
                    stream(
                        ACTION_PREDICTION_MEDIA_TYPE,
                        Some(bytes.len() as u64),
                        compressed && bytes.len() as u64 >= MIN_COMPRESSED_BYTES,
                        move |to| to.write_all(&bytes),
                    )
                }
                None => missing(),
            },
            _ => missing(),
        })
    }

    fn post(&self, path: &str, body: &[u8], compressed: bool) -> Result<Response<ServedBody>> {
        if !matches!(path, "action-results:batch" | "blobs:pack") {
            return Ok(plain(StatusCode::NOT_FOUND, "not an address of this cache"));
        }
        let digests = match parse_digests(body) {
            Ok(digests) => digests,
            Err(error) => return Ok(plain(StatusCode::BAD_REQUEST, &error.to_string())),
        };
        if path == "action-results:batch" {
            let results = digests
                .iter()
                .filter_map(|action| self.result(action))
                .collect();
            let bytes = serde_json::to_vec(&ActionResultBatch { results })?;
            return Ok(stream(
                ACTION_RESULT_BATCH_MEDIA_TYPE,
                Some(bytes.len() as u64),
                compressed,
                move |to| to.write_all(&bytes),
            ));
        }
        let cas = self.cas.clone();
        Ok(stream(BLOB_PACK_MEDIA_TYPE, None, compressed, move |to| {
            to.write_all(BLOB_PACK_MAGIC)?;
            for digest in digests {
                // The client asks again for each one that a pack leaves out.
                if let Some(file) = open_object(&cas, &digest) {
                    to.write_all(&frame_header(&digest)?)?;
                    copy_object(file, digest.size, to)?;
                }
            }
            Ok(())
        }))
    }

    fn result(&self, action: &CacheDigest) -> Option<RemoteActionResult> {
        match self.actions.find(action) {
            Ok(Some(result)) => {
                // Otherwise this machine would collect what only others use.
                self.actions.record_use(&result, SystemTime::now());
                Some(result)
            }
            Ok(None) => None,
            Err(error) => {
                log::warn!("the result of {} can't be read: {error}", action.hash);
                None
            }
        }
    }

    fn open(&self, digest: &CacheDigest) -> Option<File> {
        open_object(&self.cas, digest)
    }
}

fn capabilities() -> Capabilities {
    let mut features = CapabilityFeatures::default();
    features.action_predictions = true;
    features.action_batch = true;
    features.blob_packs = true;
    let mut limits = CapabilityLimits::default();
    limits.max_batch_items = MAX_BATCH_ITEMS as u64;
    limits.max_pack_bytes = MAX_PACK_BYTES;
    let mut capabilities = Capabilities::new(CapabilityProtocol::new(PROTOCOL_VERSION, 0));
    capabilities.digest_algorithms = vec![
        DigestAlgorithm::Blake3.as_str().into(),
        DigestAlgorithm::Sha256.as_str().into(),
    ];
    capabilities.compressors = vec!["zstd".into()];
    capabilities.features = features;
    capabilities.limits = limits;
    capabilities
}

/// An object of the size that its digest says.
fn open_object(cas: &LocalCas, digest: &CacheDigest) -> Option<File> {
    let file = File::open(cas.path_for(digest).ok()?).ok()?;
    let metadata = file.metadata().ok()?;
    (metadata.is_file() && metadata.len() == digest.size).then_some(file)
}

fn frame_header(digest: &CacheDigest) -> io::Result<Vec<u8>> {
    let algorithm = match digest.algorithm_kind().map_err(io::Error::other)? {
        DigestAlgorithm::Blake3 => 1u8,
        DigestAlgorithm::Sha256 => 2u8,
    };
    let mut header = vec![algorithm];
    header.extend(hex::decode(&digest.hash).map_err(io::Error::other)?);
    header.extend(digest.size.to_be_bytes());
    Ok(header)
}

#[cfg(test)]
#[path = "cache_server_tests.rs"]
mod tests;
