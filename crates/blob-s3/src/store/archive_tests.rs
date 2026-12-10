//! An archive file reaches the store only after its check, and only from
//! this store's boot, through the real SDK against an in-memory object
//! store.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use proxiima_core::authz::SystemAuthority;
use proxiima_core::{CompletedBlobDigests, Engine, SpiiceRegistry, StoragePorts};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

use super::super::testkit::{lazy_test_pool, store_config};
use super::*;

pub(super) const FILE: &[u8] = b"the bytes of an archived file";
const BUCKET: &str = "test-bucket";

pub(super) fn receipt(bytes: &[u8]) -> CompletedBlobDigests {
    CompletedBlobDigests {
        byte_len: u64::try_from(bytes.len()).unwrap(),
        sha256: Sha256::digest(bytes).into(),
        content_hash: *blake3::hash(bytes).as_bytes(),
    }
}

/// Objects by key, and every request line in arrival order.
#[derive(Default)]
struct Bucket {
    objects: BTreeMap<String, Vec<u8>>,
    requests: Vec<String>,
    /// While set, a PUT is applied only once this is notified, and answered
    /// then.
    held_puts: Option<Arc<tokio::sync::Notify>>,
}

/// The objects of a [`FakeS3`].
pub(super) struct ObjectsHandle(Arc<Mutex<Bucket>>);

impl ObjectsHandle {
    /// Remove the object at `key`, as a purge would.
    pub(super) fn remove(&self, key: &str) {
        self.0.lock().unwrap().objects.remove(key);
    }

    /// Hold every PUT from now on until the returned notice releases the
    /// ones waiting: a write the store applies however late, whether or not
    /// its caller still waits.
    pub(super) fn hold_puts(&self) -> Arc<tokio::sync::Notify> {
        let release = Arc::new(tokio::sync::Notify::new());
        self.0.lock().unwrap().held_puts = Some(Arc::clone(&release));
        release
    }

    /// Hold `bytes` at `key`, as an upload would.
    pub(super) fn put(&self, key: &str, bytes: &[u8]) {
        self.0
            .lock()
            .unwrap()
            .objects
            .insert(key.to_owned(), bytes.to_vec());
    }
}

/// An object store that answers the calls placement makes, a conditional
/// PUT, a GET and a HEAD, and a listing that dates every object long before
/// any lease; it refuses every other request. Each connection is served on
/// its own, so a held PUT holds up nothing else.
pub(super) struct FakeS3 {
    endpoint: String,
    bucket: Arc<Mutex<Bucket>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeS3 {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeS3 {
    pub(super) async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let endpoint = format!("http://{}", listener.local_addr().expect("address"));
        let bucket = Arc::new(Mutex::new(Bucket::default()));
        let state = Arc::clone(&bucket);
        let task = tokio::spawn(async move {
            // Dropped with this task, which aborts every connection's.
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (socket, _) = listener.accept().await.expect("accept");
                while connections.try_join_next().is_some() {}
                connections.spawn(serve(socket, Arc::clone(&state)));
            }
        });
        Self {
            endpoint,
            bucket,
            task,
        }
    }

    fn store(&self) -> (CitedBlobStore, SystemAuthority) {
        let mut config = store_config(Some(&self.endpoint), None);
        config.force_path_style = true;
        let store = CitedBlobStore::new(
            lazy_test_pool(),
            config,
            proxiima_storage_pg::PgPlatformScope::for_tests(),
        )
        .expect("store");
        let (_, authority) = Engine::new_or_panic_for_tests(
            SpiiceRegistry::new().freeze_or_panic_for_tests(),
            StoragePorts::rejecting_for_tests(),
        )
        .into_system_authority();
        store.bind_system_authority(&authority).expect("bind");
        (store, authority)
    }

    /// A store over `pg`'s database, holding objects of at most
    /// `max_blob_bytes` when given, for its boot to bind.
    pub(super) fn store_over(
        &self,
        pg: &proxiima_storage_pg::PgStorage,
        max_blob_bytes: Option<u64>,
    ) -> CitedBlobStore {
        let mut config = store_config(Some(&self.endpoint), max_blob_bytes);
        config.force_path_style = true;
        CitedBlobStore::new(
            pg.clone_pool_for_backend(),
            config,
            pg.platform_scope_for_host(),
        )
        .expect("store")
    }

    pub(super) fn objects(&self) -> BTreeMap<String, Vec<u8>> {
        self.bucket.lock().unwrap().objects.clone()
    }

    pub(super) fn requests(&self) -> Vec<String> {
        self.bucket.lock().unwrap().requests.clone()
    }

    /// Whether every request was an object PUT, GET or HEAD: nothing was
    /// removed.
    pub(super) fn only_put_get_and_head(&self) -> bool {
        self.requests().iter().all(|line| {
            line.starts_with("PUT ") || line.starts_with("GET ") || line.starts_with("HEAD ")
        })
    }

    /// A handle on the objects, for a test store that outlives this borrow.
    pub(super) fn handle(&self) -> ObjectsHandle {
        ObjectsHandle(Arc::clone(&self.bucket))
    }
}

async fn serve(mut socket: TcpStream, state: Arc<Mutex<Bucket>>) {
    let (line, body) = read_request(&mut socket).await;
    let hold = line
        .starts_with("PUT ")
        .then(|| state.lock().unwrap().held_puts.clone())
        .flatten();
    if let Some(release) = hold {
        release.notified().await;
    }
    let (status, response) = answer(&state, &line, body);
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nETag: \"etag\"\r\nConnection: close\r\n\r\n",
        response.len()
    );
    // A caller that gave up has closed the connection; the write stays applied.
    if socket.write_all(head.as_bytes()).await.is_ok() {
        let _ = socket.write_all(&response).await;
    }
}

async fn read_request(socket: &mut TcpStream) -> (String, Vec<u8>) {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let read = socket.read(&mut buffer).await.expect("read");
        assert_ne!(
            read, 0,
            "the request completes before the connection closes"
        );
        bytes.extend_from_slice(&buffer[..read]);
        let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&bytes[..end]).into_owned();
        let length = head
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|value| value.trim().parse::<usize>().expect("length"))
            })
            .unwrap_or(0);
        if bytes.len() >= end + 4 + length {
            let line = head.lines().next().expect("request line").to_owned();
            return (line, bytes[end + 4..end + 4 + length].to_vec());
        }
    }
}

fn answer(state: &Mutex<Bucket>, line: &str, body: Vec<u8>) -> (&'static str, Vec<u8>) {
    let mut bucket = state.lock().unwrap();
    bucket.requests.push(line.to_owned());
    let target = line.split(' ').nth(1).expect("request target");
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    let key = path
        .strip_prefix(&format!("/{BUCKET}/"))
        .filter(|key| !key.is_empty())
        .map(ToOwned::to_owned);
    let not_found = || {
        (
            "404 Not Found",
            b"<Error><Code>NoSuchKey</Code></Error>".to_vec(),
        )
    };
    match (line.split(' ').next(), key) {
        (Some("PUT"), Some(key)) if bucket.objects.contains_key(&key) => (
            "412 Precondition Failed",
            b"<Error><Code>PreconditionFailed</Code></Error>".to_vec(),
        ),
        (Some("PUT"), Some(key)) => {
            bucket.objects.insert(key, body);
            ("200 OK", Vec::new())
        }
        (Some("GET"), Some(key)) => bucket
            .objects
            .get(&key)
            .map_or_else(not_found, |bytes| ("200 OK", bytes.clone())),
        // A HEAD answer carries no body.
        (Some("HEAD"), Some(key)) if bucket.objects.contains_key(&key) => ("200 OK", Vec::new()),
        (Some("HEAD"), Some(_)) => ("404 Not Found", Vec::new()),
        (Some("GET"), None) if target.contains("list-type=2") => {
            ("200 OK", listing(&bucket, target))
        }
        _ => (
            "501 Not Implemented",
            b"<Error><Code>NotImplemented</Code></Error>".to_vec(),
        ),
    }
}

/// One page listing every object under the target's prefix, each written
/// long ago.
fn listing(bucket: &Bucket, target: &str) -> Vec<u8> {
    let prefix = target
        .split(['?', '&'])
        .find_map(|pair| pair.strip_prefix("prefix="))
        .unwrap_or("")
        .replace("%2F", "/");
    let mut contents = String::new();
    for (key, bytes) in bucket
        .objects
        .iter()
        .filter(|(key, _)| key.starts_with(&prefix))
    {
        let _ = write!(
            contents,
            "<Contents><Key>{key}</Key><LastModified>2020-01-01T00:00:00.000Z</LastModified><Size>{}</Size></Contents>",
            bytes.len()
        );
    }
    format!(
        "<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>{BUCKET}</Name><Prefix>{prefix}</Prefix><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"
    )
    .into_bytes()
}

fn file(upload_id: Uuid, digests: CompletedBlobDigests) -> ImportFile {
    ImportFile::new_for_tests(Uuid::now_v7(), upload_id, digests)
}

#[tokio::test]
async fn altered_bytes_and_a_wrong_length_are_refused_before_any_write() {
    let s3 = FakeS3::start().await;
    let (store, authority) = s3.store();
    let upload_id = Uuid::now_v7();

    let mut altered = FILE.to_vec();
    altered[0] ^= 1;
    let error = store
        .place(
            &authority.binding(),
            ImportLease::new_for_tests(),
            &file(upload_id, receipt(FILE)),
            altered,
        )
        .await
        .expect_err("altered bytes");
    assert!(
        matches!(
            error,
            ArchiveFileError::Altered(ArchiveFileDigest::ContentHash)
        ),
        "{error:?}"
    );

    let wrong_sha256 = CompletedBlobDigests {
        sha256: [0; 32],
        ..receipt(FILE)
    };
    let error = store
        .place(
            &authority.binding(),
            ImportLease::new_for_tests(),
            &file(upload_id, wrong_sha256),
            FILE.to_vec(),
        )
        .await
        .expect_err("a receipt the bytes do not match");
    assert!(
        matches!(error, ArchiveFileError::Altered(ArchiveFileDigest::Sha256)),
        "{error:?}"
    );

    for bytes in [&FILE[..FILE.len() - 1], &[FILE, b"!"].concat()[..]] {
        let error = store
            .place(
                &authority.binding(),
                ImportLease::new_for_tests(),
                &file(upload_id, receipt(FILE)),
                bytes.to_vec(),
            )
            .await
            .expect_err("a length the receipt does not declare");
        assert!(matches!(error, ArchiveFileError::WrongLength), "{error:?}");
    }
    assert!(s3.requests().is_empty(), "{:?}", s3.requests());
}

#[tokio::test]
async fn another_boot_places_nothing() {
    let s3 = FakeS3::start().await;
    let (store, _) = s3.store();
    let (_, stranger) = s3.store();
    let error = store
        .place(
            &stranger.binding(),
            ImportLease::new_for_tests(),
            &file(Uuid::now_v7(), receipt(FILE)),
            FILE.to_vec(),
        )
        .await
        .expect_err("the store is not the stranger's");
    assert!(matches!(error, ArchiveFileError::Store(_)), "{error:?}");
    assert!(s3.requests().is_empty(), "{:?}", s3.requests());
}
