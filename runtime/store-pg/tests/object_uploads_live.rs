//! An object without a row in the catalog is never found again, so none may stay
//! behind, whatever happens at the end of an upload. The object store is in memory
//! and can go wrong on demand.

use std::{fmt, sync::Arc, time::Duration};

use futures_util::{TryStreamExt as _, stream::BoxStream};
use harness::{
    BlobRef,
    storage::{BlobSource, BlobStore as _, BlobStoreError},
};
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    ObjectStoreExt as _, PutMultipartOptions, PutOptions, PutPayload, PutResult, Result,
    UploadPart, memory::InMemory, path::Path,
};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use store_pg::{PgStore, PgStoreConfig};
use tokio::sync::Semaphore;
use uuid::Uuid;

/// What happens when an object is made.
#[derive(Clone, Debug)]
struct Making {
    begun: Arc<Semaphore>,
    /// Has a permit for each object that may be made.
    allowed: Arc<Semaphore>,
    /// The object is made, and the answer is lost.
    loses_answer: bool,
}

impl Making {
    async fn make(&self, making: impl Future<Output = Result<PutResult>>) -> Result<PutResult> {
        self.begun.add_permits(1);
        self.allowed.acquire().await.unwrap().forget();
        let made = making.await?;
        if self.loses_answer {
            return Err(object_store::Error::Generic {
                store: "test",
                source: "the answer is lost".into(),
            });
        }
        Ok(made)
    }
}

#[derive(Debug)]
struct Objects {
    inner: InMemory,
    making: Making,
}

#[derive(Debug)]
struct Upload {
    inner: Box<dyn MultipartUpload>,
    making: Making,
}

#[async_trait::async_trait]
impl MultipartUpload for Upload {
    fn put_part(&mut self, data: PutPayload) -> UploadPart {
        self.inner.put_part(data)
    }

    async fn complete(&mut self) -> Result<PutResult> {
        self.making.make(self.inner.complete()).await
    }

    async fn abort(&mut self) -> Result<()> {
        self.inner.abort().await
    }
}

impl fmt::Display for Objects {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.inner)
    }
}

#[async_trait::async_trait]
impl ObjectStore for Objects {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        options: PutOptions,
    ) -> Result<PutResult> {
        let put = self.inner.put_opts(location, payload, options);
        self.making.make(put).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        options: PutMultipartOptions,
    ) -> Result<Box<dyn MultipartUpload>> {
        Ok(Box::new(Upload {
            inner: self.inner.put_multipart_opts(location, options).await?,
            making: self.making.clone(),
        }))
    }

    async fn get_opts(&self, location: &Path, options: GetOptions) -> Result<GetResult> {
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, Result<Path>>,
    ) -> BoxStream<'static, Result<Path>> {
        self.inner.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

struct World {
    store: PgStore,
    objects: Arc<Objects>,
    /// Another one than that of the store.
    pool: PgPool,
    /// The name of the store's connections.
    name: String,
}

/// Small enough for one part, and too large for the database.
const SIZE: usize = 100_000;

impl World {
    async fn new(loses_answer: bool) -> Self {
        let url = std::env::var("LIGHTSPEED_TEST_POSTGRES_URL")
            .expect("LIGHTSPEED_TEST_POSTGRES_URL is set; see scripts/dev/env.sh");
        let options: PgConnectOptions = url.parse().unwrap();
        let name = format!("uploads-{}", Uuid::new_v4().simple());
        let pool = PgPool::connect(&url).await.unwrap();
        PgStore::migrate(&pool).await.unwrap();
        let objects = Arc::new(Objects {
            inner: InMemory::new(),
            making: Making {
                begun: Arc::new(Semaphore::new(0)),
                allowed: Arc::new(Semaphore::new(0)),
                loses_answer,
            },
        });
        let store = PgStore::with_object_store(
            PgPoolOptions::new()
                .max_connections(2)
                .connect_with(options.application_name(&name))
                .await
                .unwrap(),
            objects.clone(),
            PgStoreConfig::new(Uuid::new_v4()).with_inline_threshold_bytes(1024),
        );
        store.ensure_universe().await.unwrap();
        Self {
            store,
            objects,
            pool,
            name,
        }
    }

    /// Store a content, and stop just before its object is made.
    async fn begin(&self, streamed: bool) -> Writing {
        let store = self.store.clone();
        let writing = tokio::spawn(async move {
            let bytes = vec![7; SIZE];
            if streamed {
                let expected = BlobRef::from_bytes(&bytes);
                let mut source = Bytes(bytes);
                store.put_stream(&expected, SIZE as u64, &mut source).await
            } else {
                store.put_bytes(bytes).await
            }
        });
        self.objects.making.begun.acquire().await.unwrap().forget();
        writing
    }

    fn go_on(&self) {
        self.objects.making.allowed.add_permits(1);
    }

    async fn keys(&self) -> Vec<String> {
        let objects = self
            .objects
            .inner
            .list(None)
            .map_ok(|object| object.location);
        let keys: Vec<Path> = objects.try_collect().await.unwrap();
        keys.iter().map(Path::to_string).collect()
    }

    async fn key_in_catalog(&self) -> Option<String> {
        sqlx::query_scalar("SELECT object_key FROM cas_blobs WHERE universe_id = $1")
            .bind(self.store.config().universe_id)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }

    async fn end(self) {
        store_pg::delete_universe(&self.pool, self.store.config().universe_id)
            .await
            .unwrap();
    }
}

type Writing = tokio::task::JoinHandle<Result<BlobRef, BlobStoreError>>;

struct Bytes(Vec<u8>);

#[async_trait::async_trait]
impl BlobSource for Bytes {
    async fn read_chunk(&mut self, max_bytes: usize) -> Result<Vec<u8>, BlobStoreError> {
        let rest = self.0.split_off(self.0.len().min(max_bytes));
        Ok(std::mem::replace(&mut self.0, rest))
    }
}

async fn eventually(what: &str, mut is_so: impl AsyncFnMut() -> bool) {
    for _ in 0..200 {
        if is_so().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{what}");
}

/// Syncs are dropped at any point, for example when a machine is lost.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires PostgreSQL"]
async fn pg_live_an_upload_of_a_caller_that_is_gone_gets_its_row() {
    for streamed in [true, false] {
        let world = World::new(false).await;
        let writing = world.begin(streamed).await;
        writing.abort();
        assert!(writing.await.unwrap_err().is_cancelled());
        world.go_on();
        eventually("the object has no row", async || {
            let key = world.key_in_catalog().await;
            key.is_some() && world.keys().await == key.into_iter().collect::<Vec<_>>()
        })
        .await;
        world.end().await;
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires PostgreSQL"]
async fn pg_live_an_object_that_cannot_get_a_row_is_removed() {
    for streamed in [true, false] {
        let world = World::new(false).await;
        let writing = world.begin(streamed).await;
        // The database loses its connections.
        sqlx::query(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = $1",
        )
        .bind(&world.name)
        .execute(&world.pool)
        .await
        .unwrap();
        world.go_on();
        writing.await.unwrap().unwrap_err();
        eventually("the object is still there", async || {
            world.keys().await.is_empty()
        })
        .await;
        assert_eq!(world.key_in_catalog().await, None);
        world.end().await;
    }
}

/// The connection can be lost while the row is committed. Then nobody knows at first
/// whether the object has one.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires PostgreSQL"]
async fn pg_live_an_object_with_a_row_is_never_removed() {
    let world = World::new(false).await;
    let writing = world.begin(true).await;
    let blob = BlobRef::from_bytes(&vec![7; SIZE]);
    let other = "universes/other.bin";
    let bytes = PutPayload::from_static(b"other");
    let path = Path::from(other);
    world.objects.inner.put(&path, bytes).await.unwrap();

    world.go_on();
    writing.await.unwrap().unwrap();
    let key = world.key_in_catalog().await.unwrap();
    // The upload has not ended for others as long as it holds its lock.
    let mut upload = world.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("object/{other}"))
        .execute(&mut *upload)
        .await
        .unwrap();
    let remove = async |key: &str| world.store.remove_object_without_row(&blob, key).await;
    remove(other).await.unwrap_err();
    remove(&key).await.unwrap();
    assert_eq!(world.keys().await.len(), 2);

    upload.rollback().await.unwrap();
    remove(other).await.unwrap();
    assert_eq!(world.keys().await, [key]);
    assert_eq!(world.store.read_bytes(&blob).await.unwrap().len(), SIZE);
    world.end().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires PostgreSQL"]
async fn pg_live_an_object_that_was_made_without_an_answer_is_removed() {
    for streamed in [true, false] {
        let world = World::new(true).await;
        let writing = world.begin(streamed).await;
        world.go_on();
        writing.await.unwrap().unwrap_err();
        eventually("the object is still there", async || {
            world.keys().await.is_empty()
        })
        .await;
        world.end().await;
    }
}
