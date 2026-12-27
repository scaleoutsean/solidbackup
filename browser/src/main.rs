use std::{
    collections::BTreeMap,
    env,
    io::{self, Read, Write},
    path::{Component, Path},
    sync::Arc,
};

use anyhow::{Context, Result, anyhow, bail};
use axum::{
    Json, Router,
    body::Body,
    extract::{Query, State},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use bytes::Bytes;
use flate2::{Compression, write::GzEncoder};
use rustic_backend::BackendOptions;
use rustic_core::{
    Credentials, IndexedFullStatus, LsOptions, Repository, RepositoryOptions,
    repofile::{Node, NodeType},
    vfs::OpenFile,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, mpsc};
use tokio_stream::wrappers::ReceiverStream;

type Repo = Repository<IndexedFullStatus>;

#[derive(Clone)]
struct App {
    config: Arc<Config>,
    jobs: Arc<Semaphore>,
}

struct Config {
    repository: String,
    options: BTreeMap<String, String>,
    password: String,
    last_maintenance: Option<String>,
    next_maintenance: Option<String>,
    allowed_hosts: Vec<String>,
}

impl Config {
    fn from_env() -> Result<Self> {
        let repository = env::var("RUSTIC_REPOSITORY").context("RUSTIC_REPOSITORY is required")?;
        let mut options = BTreeMap::new();
        for (key, value) in env::vars() {
            if let Some(key) = key.strip_prefix("RUSTIC_REPO_OPT_") {
                options.insert(key.to_ascii_lowercase(), value);
            }
        }
        for (source, target) in [
            ("RUSTIC_S3_ENDPOINT", "endpoint"),
            ("RUSTIC_S3_BUCKET", "bucket"),
            ("RUSTIC_S3_ROOT", "root"),
            ("AWS_REGION", "region"),
            ("AWS_DEFAULT_REGION", "region"),
            ("AWS_ACCESS_KEY_ID", "access_key_id"),
            ("AWS_SECRET_ACCESS_KEY", "secret_access_key"),
            ("AWS_SESSION_TOKEN", "session_token"),
        ] {
            if let Ok(value) = env::var(source) {
                options.entry(target.into()).or_insert(value);
            }
        }
        let password = match env::var("RUSTIC_PASSWORD_FILE") {
            Ok(path) => std::fs::read_to_string(path)
                .context("cannot read RUSTIC_PASSWORD_FILE")?
                .trim_end_matches(['\r', '\n'])
                .to_owned(),
            Err(_) => env::var("RUSTIC_PASSWORD")
                .context("set RUSTIC_PASSWORD or RUSTIC_PASSWORD_FILE")?,
        };
        Ok(Self {
            repository,
            options,
            password,
            last_maintenance: env::var("BROWSER_LAST_MAINTENANCE").ok(),
            next_maintenance: env::var("BROWSER_NEXT_MAINTENANCE").ok(),
            allowed_hosts: env::var("BROWSER_ALLOWED_HOSTS")
                .unwrap_or_else(|_| "localhost,127.0.0.1,::1".into())
                .split(',')
                .map(|host| host.trim().to_ascii_lowercase())
                .filter(|host| !host.is_empty())
                .collect(),
        })
    }

    fn open(&self) -> Result<Repo> {
        let backends = BackendOptions::default()
            .repository(self.repository.clone())
            .options(self.options.clone())
            .to_backends()?;
        Ok(
            Repository::new(&RepositoryOptions::default().no_cache(true), &backends)?
                .open(&Credentials::password(&self.password))?
                .to_indexed()?,
        )
    }
}

#[derive(Deserialize)]
struct Location {
    snapshot: String,
    #[serde(default)]
    path: String,
}

fn validate_location(location: &Location) -> Result<()> {
    if location.snapshot.len() != 64 || !location.snapshot.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid snapshot ID");
    }
    if location.path.starts_with('/')
        || location
            .path
            .split('/')
            .any(|part| part == "." || part == "..")
        || location.path.contains('\0')
    {
        bail!("invalid path");
    }
    Ok(())
}

fn node(repo: &Repo, loc: &Location) -> Result<Node> {
    validate_location(loc)?;
    let snap = repo.get_snapshot_from_str(&loc.snapshot, |_| true)?;
    Ok(repo.node_from_path(snap.tree, Path::new(&loc.path))?)
}

#[derive(Serialize)]
struct Entry {
    name: String,
    path: Option<String>,
    kind: String,
    size: Option<u64>,
    modified: Option<String>,
    mode: Option<String>,
}

fn entry(base: &str, path: &Path, item: Node) -> Entry {
    let name = item.name().to_string_lossy().into_owned();
    let path = path.to_str().map(|path| {
        if base.is_empty() {
            path.to_owned()
        } else {
            format!("{base}/{path}")
        }
    });
    Entry {
        name,
        path,
        kind: match item.node_type {
            NodeType::File => "file",
            NodeType::Dir => "dir",
            NodeType::Symlink { .. } => "symlink",
            _ => "special",
        }
        .into(),
        size: item.is_file().then_some(item.meta.size),
        modified: item.meta.mtime.map(|t| t.to_string()),
        mode: item.meta.mode.map(|m| format!("{:04o}", m & 0o7777)),
    }
}

#[derive(Serialize)]
struct Snapshot {
    id: String,
    time: String,
    host: String,
    tags: String,
    paths: String,
    label: String,
}

#[derive(Serialize)]
struct Overview {
    snapshots: Vec<Snapshot>,
    last_maintenance: Option<String>,
    next_maintenance: Option<String>,
}

type ApiResult<T> = std::result::Result<T, ApiError>;

struct ApiError(anyhow::Error);
impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(error: E) -> Self {
        Self(error.into())
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        tracing::error!("{:#}", self.0);
        (
            StatusCode::BAD_REQUEST,
            "Request failed; check server logs.",
        )
            .into_response()
    }
}

async fn run_job<T: Send + 'static>(
    app: App,
    f: impl FnOnce(&Config) -> Result<T> + Send + 'static,
) -> ApiResult<T> {
    let permit = app.jobs.acquire_owned().await?;
    Ok(tokio::task::spawn_blocking(move || {
        let _permit = permit;
        f(&app.config)
    })
    .await??)
}

async fn overview(State(app): State<App>) -> ApiResult<Json<Overview>> {
    Ok(Json(
        run_job(app, |config| {
            let repo = config.open()?;
            let mut snapshots = repo.get_all_snapshots()?;
            snapshots.sort_by(|a, b| b.time.cmp(&a.time));
            Ok(Overview {
                snapshots: snapshots
                    .into_iter()
                    .map(|s| Snapshot {
                        id: s.id.to_hex().to_string(),
                        time: s.time.timestamp().to_string(),
                        host: s.hostname,
                        tags: s.tags.to_string(),
                        paths: s.paths.to_string(),
                        label: s.label,
                    })
                    .collect(),
                last_maintenance: config.last_maintenance.clone(),
                next_maintenance: config.next_maintenance.clone(),
            })
        })
        .await?,
    ))
}

async fn list(State(app): State<App>, Query(loc): Query<Location>) -> ApiResult<Json<Vec<Entry>>> {
    Ok(Json(
        run_job(app, move |config| {
            let repo = config.open()?;
            let dir = node(&repo, &loc)?;
            if !dir.is_dir() {
                bail!("not a directory");
            }
            let opts = LsOptions::default().recursive(false);
            repo.ls(&dir, &opts)?
                .map(|result| {
                    let (path, item) = result?;
                    Ok(entry(&loc.path, &path, item))
                })
                .collect()
        })
        .await?,
    ))
}

#[derive(Serialize)]
struct DirectorySize {
    bytes: u64,
    files: u64,
}

fn directory_size(repo: &Repo, dir: &Node) -> Result<DirectorySize> {
    if !dir.is_dir() {
        bail!("not a directory");
    }
    let mut result = DirectorySize { bytes: 0, files: 0 };
    for item in repo.ls(dir, &LsOptions::default())? {
        let (_, item) = item?;
        if item.is_file() {
            result.bytes = result
                .bytes
                .checked_add(item.meta.size)
                .context("directory too large")?;
            result.files += 1;
        } else if !item.is_dir() && !item.is_symlink() {
            bail!("directory contains a special file that cannot be archived");
        }
    }
    Ok(result)
}

async fn size(
    State(app): State<App>,
    Query(loc): Query<Location>,
) -> ApiResult<Json<DirectorySize>> {
    Ok(Json(
        run_job(app, move |config| {
            let repo = config.open()?;
            directory_size(&repo, &node(&repo, &loc)?)
        })
        .await?,
    ))
}

struct ChannelWriter(mpsc::Sender<io::Result<Bytes>>);
impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let len = buf.len().min(64 * 1024);
        self.0
            .blocking_send(Ok(Bytes::copy_from_slice(&buf[..len])))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "client disconnected"))?;
        Ok(len)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct FileReader<'a> {
    repo: &'a Repo,
    file: OpenFile,
    offset: usize,
    size: usize,
}
impl Read for FileReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = buf.len().min(self.size.saturating_sub(self.offset));
        if len == 0 {
            return Ok(0);
        }
        let bytes = self
            .repo
            .read_file_at(&self.file, self.offset, len)
            .map_err(io::Error::other)?;
        if bytes.is_empty() {
            return Err(io::Error::other("unexpected end of file"));
        }
        buf[..bytes.len()].copy_from_slice(&bytes);
        self.offset += bytes.len();
        Ok(bytes.len())
    }
}

fn file_reader<'a>(repo: &'a Repo, node: &Node) -> Result<FileReader<'a>> {
    Ok(FileReader {
        repo,
        file: repo.open_file(node)?,
        offset: 0,
        size: usize::try_from(node.meta.size)?,
    })
}

fn archive(repo: &Repo, dir: &Node, writer: ChannelWriter) -> Result<()> {
    let encoder = GzEncoder::new(writer, Compression::default());
    let mut tar = tar::Builder::new(encoder);
    for entry in repo.ls(dir, &LsOptions::default())? {
        let (path, node) = entry?;
        if path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        {
            bail!("unsafe archive path");
        }
        let mut header = tar::Header::new_gnu();
        header.set_mode(
            node.meta
                .mode
                .unwrap_or(if node.is_dir() { 0o755 } else { 0o644 })
                & 0o7777,
        );
        header.set_uid(u64::from(node.meta.uid.unwrap_or(0)));
        header.set_gid(u64::from(node.meta.gid.unwrap_or(0)));
        header.set_mtime(
            node.meta
                .mtime
                .and_then(|t| u64::try_from(t.as_second()).ok())
                .unwrap_or(0),
        );
        if node.is_dir() {
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_cksum();
            tar.append_data(&mut header, path, io::empty())?;
        } else if node.is_file() {
            header.set_size(node.meta.size);
            header.set_cksum();
            tar.append_data(&mut header, path, file_reader(repo, &node)?)?;
        } else if let NodeType::Symlink { .. } = &node.node_type {
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            tar.append_link(&mut header, path, node.node_type.to_link())?;
        } else {
            bail!("directory contains a special file that cannot be archived");
        }
    }
    tar.into_inner()?.finish()?;
    Ok(())
}

async fn download(State(app): State<App>, Query(loc): Query<Location>) -> ApiResult<Response> {
    validate_location(&loc)?;
    let permit = app.jobs.acquire_owned().await?;
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(4);
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let result = (|| -> Result<()> {
            let repo = app.config.open()?;
            let target = node(&repo, &loc)?;
            if !target.is_file() && !target.is_dir() {
                bail!("only files and directories can be downloaded");
            }
            if target.is_dir() {
                directory_size(&repo, &target)?;
            }
            let name = target.name().to_string_lossy().into_owned();
            let name = if name.is_empty() {
                "backup".to_owned()
            } else {
                name
            };
            let filename = if target.is_dir() {
                format!("{name}.tar.gz")
            } else {
                name
            };
            let length = target.is_file().then_some(target.meta.size);
            ready_tx
                .send((filename, length))
                .map_err(|_| anyhow!("client disconnected"))?;
            let writer = ChannelWriter(tx.clone());
            if target.is_dir() {
                archive(&repo, &target, writer)?;
            } else {
                io::copy(&mut file_reader(&repo, &target)?, &mut { writer })?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            tracing::error!("download failed: {error:#}");
            let _ = tx.blocking_send(Err(io::Error::other("download failed")));
        }
    });
    let (filename, length) = ready_rx
        .await
        .context("unable to prepare download; check server logs")?;
    let mut response = Response::new(Body::from_stream(ReceiverStream::new(rx)));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    let encoded = filename
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect::<String>();
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!(
            "attachment; filename=\"download\"; filename*=UTF-8''{encoded}"
        ))?,
    );
    if let Some(length) = length {
        response.headers_mut().insert(
            header::CONTENT_LENGTH,
            HeaderValue::from_str(&length.to_string())?,
        );
    }
    Ok(response)
}

async fn index() -> Html<&'static str> {
    Html(include_str!("../static/index.html"))
}

async fn protect(State(app): State<App>, request: axum::extract::Request, next: Next) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<axum::http::uri::Authority>().ok())
        .map(|authority| {
            authority
                .host()
                .trim_matches(['[', ']'])
                .to_ascii_lowercase()
        });
    if !host.is_some_and(|host| app.config.allowed_hosts.contains(&host)) {
        return (StatusCode::FORBIDDEN, "Host not allowed").into_response();
    }
    if request
        .headers()
        .get("sec-fetch-site")
        .is_some_and(|site| site == "cross-site")
    {
        return (StatusCode::FORBIDDEN, "Cross-site requests are not allowed").into_response();
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'"));
    response
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let config = Config::from_env()?;
    let app = App {
        config: Arc::new(config),
        jobs: Arc::new(Semaphore::new(4)),
    };
    let router = Router::new()
        .route("/", get(index))
        .route("/api/overview", get(overview))
        .route("/api/list", get(list))
        .route("/api/size", get(size))
        .route("/api/download", get(download))
        .layer(middleware::from_fn_with_state(app.clone(), protect))
        .with_state(app);
    let address = env::var("BROWSER_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let listener = tokio::net::TcpListener::bind(&address).await?;
    tracing::info!("listening on {address}");
    axum::serve(listener, router).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use rustic_core::{BackupOptions, ConfigOptions, KeyOptions, PathList, SnapshotOptions};
    use tower::ServiceExt;

    #[tokio::test]
    async fn rejects_untrusted_hosts_and_cross_site_requests() -> Result<()> {
        let config = Config {
            repository: String::new(),
            options: BTreeMap::new(),
            password: String::new(),
            last_maintenance: None,
            next_maintenance: None,
            allowed_hosts: vec!["localhost".into()],
        };
        let app = App {
            config: Arc::new(config),
            jobs: Arc::new(Semaphore::new(1)),
        };
        let router = Router::new()
            .route("/", get(index))
            .layer(middleware::from_fn_with_state(app, protect));
        let request = |host, site| {
            Request::builder()
                .uri("/")
                .header(header::HOST, host)
                .header("sec-fetch-site", site)
                .body(Body::empty())
                .unwrap()
        };
        let response = router
            .clone()
            .oneshot(request("localhost:8080", "same-origin"))
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            router
                .clone()
                .oneshot(request("example.com", "same-origin"))
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            router
                .oneshot(request("localhost", "cross-site"))
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        Ok(())
    }

    #[test]
    fn location_requires_full_id_and_rejects_traversal() {
        let valid = "a".repeat(64);
        for path in ["../secret", "a/../secret", "/absolute", "./x", "a\0b"] {
            assert!(
                validate_location(&Location {
                    snapshot: valid.clone(),
                    path: path.into()
                })
                .is_err()
            );
        }
        assert!(
            validate_location(&Location {
                snapshot: "12345678".into(),
                path: "".into()
            })
            .is_err()
        );
        assert!(
            validate_location(&Location {
                snapshot: valid,
                path: "a/file with spaces".into()
            })
            .is_ok()
        );
    }

    #[test]
    fn reads_and_archives_a_real_repository() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("input");
        std::fs::create_dir(&source)?;
        std::fs::write(source.join("example.txt"), b"hello")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink("example.txt", source.join("link"))?;
        let repository = temp.path().join("repository");
        let backends = BackendOptions::default()
            .repository(repository.to_str().unwrap())
            .to_backends()?;
        let repo = Repository::new(&RepositoryOptions::default().no_cache(true), &backends)?
            .init(
                &Credentials::password("test"),
                &KeyOptions::default(),
                &ConfigOptions::default(),
            )?
            .to_indexed()?;
        let paths = PathList::from_string(source.to_str().unwrap())?.sanitize()?;
        let snapshot = repo.backup(
            &BackupOptions::default(),
            &paths,
            SnapshotOptions::default().to_snapshot()?,
        )?;
        let repo = Repository::new(&RepositoryOptions::default().no_cache(true), &backends)?
            .open(&Credentials::password("test"))?
            .to_indexed()?;
        let dir = repo.node_from_path(snapshot.tree, source.strip_prefix("/")?)?;
        let size = directory_size(&repo, &dir)?;
        assert_eq!((size.bytes, size.files), (5, 1));
        let file =
            repo.node_from_path(snapshot.tree, source.join("example.txt").strip_prefix("/")?)?;
        let mut content = Vec::new();
        file_reader(&repo, &file)?.read_to_end(&mut content)?;
        assert_eq!(content, b"hello");

        let (tx, mut rx) = mpsc::channel::<io::Result<Bytes>>(4);
        let reader = std::thread::spawn(move || {
            let mut output = Vec::new();
            while let Some(bytes) = rx.blocking_recv() {
                output.extend(bytes.unwrap());
            }
            output
        });
        archive(&repo, &dir, ChannelWriter(tx))?;
        let data = reader.join().unwrap();
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(data.as_slice()));
        let entries = archive
            .entries()?
            .map(|entry| {
                let mut entry = entry.unwrap();
                let path = entry.path().unwrap().into_owned();
                let kind = entry.header().entry_type();
                let mut data = Vec::new();
                entry.read_to_end(&mut data).unwrap();
                (path, kind, data)
            })
            .collect::<Vec<_>>();
        assert!(
            entries
                .iter()
                .any(|(path, _, data)| path == Path::new("example.txt") && data == b"hello")
        );
        #[cfg(unix)]
        assert!(
            entries
                .iter()
                .any(|(path, kind, _)| path == Path::new("link") && kind.is_symlink())
        );
        Ok(())
    }
}
