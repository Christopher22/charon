//! Serving a folder of static files next to the REST interface: `charon http kb.pl --static DIR`.
//!
//! The point is a frontend on the same origin as the API it reads, so that it needs no CORS at
//! all and no second server to host it.
//!
//! # A snapshot, not a file server
//!
//! The folder is read once, into memory, when the server starts, and read again on `SIGHUP`
//! together with the knowledge base. No request ever touches the filesystem. That settles the
//! usual file-server hazards: a request path is only ever a key into a map, so `..`, encoded
//! separators and symlinks swapped in after startup cannot reach anything that was not in the
//! folder when it was read. It also makes every validator exact: the `ETag` is a hash of the
//! bytes being served, computed once.
//!
//! What the walk leaves out is decided once too: any path with a component starting with `.`
//! (`.git`, `.env`), a symlink whose target lies outside the folder, and anything that is not a
//! regular file or directory.
//!
//! # Sharing the root with the API
//!
//! Files are served from `/`, behind the API: a path is a file's only when no predicate or
//! collection answers it. Both sets are known when the server loads, so a file whose path the API
//! also claims is refused then — at startup, and on a reload, which then keeps the previous
//! catalog *and* the previous snapshot — rather than one silently shadowing the other.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use parking_lot::{RwLock, RwLockReadGuard};
use percent_encoding::percent_decode_str;

use crate::service::{Catalog, Service, StartupError};

use super::problem::{Kind, Problem};

/// The default for `--static-max-bytes`.
pub const DEFAULT_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// The most files a snapshot may hold. Not a flag: its job is to make `--static ~` fail fast,
/// before it has walked a home directory, and no frontend comes near it.
pub const MAX_FILES: usize = 10_000;

/// The file a directory answers with.
const INDEX: &str = "index.html";

/// Paths the router claims for itself, whatever the knowledge base says.
const RESERVED: &[&str] = &["openapi.json"];

/// A folder of static files, served from memory and reloadable.
pub struct StaticFiles {
    root: PathBuf,
    max_bytes: u64,
    current: RwLock<Arc<Snapshot>>,
}

impl StaticFiles {
    /// Reads `root` into memory.
    pub fn load(root: impl Into<PathBuf>, max_bytes: u64) -> Result<Self, StaticError> {
        let root = root.into();
        let snapshot = Snapshot::load(&root, max_bytes)?;
        Ok(StaticFiles {
            root,
            max_bytes,
            current: RwLock::new(Arc::new(snapshot)),
        })
    }

    /// The folder this was read from.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The snapshot being served.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.current.read())
    }

    /// The lock readers take so that a catalog and a snapshot are always read as a pair; see
    /// [`StaticFiles::reload`].
    pub(super) fn read(&self) -> RwLockReadGuard<'_, Arc<Snapshot>> {
        self.current.read()
    }

    /// Fails if any file in the current snapshot claims a path `catalog` answers.
    pub fn check(&self, catalog: &Catalog) -> Result<(), StaticError> {
        self.snapshot().check(catalog)
    }

    /// Ties this folder to `service`: from now on a reload of the knowledge base alone — as
    /// happens after a query overran its deadline — is refused if the new catalog clashes with
    /// the files being served.
    pub fn guard(self: &Arc<Self>, service: &Service) {
        let files = Arc::clone(self);
        let admission = Box::new(move |catalog: &Catalog| {
            files.check(catalog).map_err(|error| error.to_string())
        });
        if service.set_admission(admission).is_err() {
            tracing::warn!("the service already had an admission check; static files not guarded");
        }
    }

    /// Re-reads the folder and the knowledge base, and swaps in both or neither.
    ///
    /// The new snapshot is read first, then the new catalog is built, then the two are checked
    /// against each other. Only then is anything replaced, and the snapshot's write lock is held
    /// across the catalog swap, so a request — which takes the read lock before it reads the
    /// catalog — sees either both old or both new.
    pub fn reload(&self, service: &Service) -> Result<(), StartupError> {
        let fresh = Snapshot::load(&self.root, self.max_bytes)
            .map(Arc::new)
            .map_err(|error| StartupError::Refused(error.to_string()))?;
        let guard = service.reload_with(|catalog| {
            fresh.check(catalog).map_err(|error| error.to_string())?;
            let mut current = self.current.write();
            *current = Arc::clone(&fresh);
            Ok(current)
        })?;
        drop(guard);
        tracing::info!(
            files = fresh.len(),
            bytes = fresh.bytes(),
            root = %self.root.display(),
            "static files reloaded"
        );
        Ok(())
    }
}

impl fmt::Debug for StaticFiles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StaticFiles")
            .field("root", &self.root)
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

/// One file, ready to be served.
#[derive(Debug)]
struct Asset {
    body: Bytes,
    content_type: HeaderValue,
    etag: HeaderValue,
    last_modified: Option<HeaderValue>,
}

/// The folder's contents at one moment.
#[derive(Debug, Default)]
pub struct Snapshot {
    /// Relative path (`/`-separated, no leading slash) → file.
    files: HashMap<String, Asset>,
    /// Directories holding an `index.html`, as relative paths; the root is `""`.
    directories: HashSet<String>,
    bytes: u64,
}

impl Snapshot {
    /// How many files this holds.
    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// How many bytes this holds.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Whether there is a root `index.html` to answer `/` with.
    pub fn has_index(&self) -> bool {
        self.files.contains_key(INDEX)
    }

    fn load(root: &Path, max_bytes: u64) -> Result<Self, StaticError> {
        let io_error = |path: &Path, cause| StaticError::Io {
            path: path.to_path_buf(),
            cause,
        };
        let canonical_root = root.canonicalize().map_err(|cause| io_error(root, cause))?;
        if !canonical_root.is_dir() {
            return Err(StaticError::NotADirectory(root.to_path_buf()));
        }

        let mut snapshot = Snapshot::default();
        // Directories still to read, as (canonical path, relative path, canonical ancestors). A
        // link back to an ancestor is a loop and is not followed. Deduplicating on the canonical
        // path alone would be wrong: two names for one directory (`real/` and a link `alias` to
        // it) must both be served, and which one survived would depend on `read_dir` order.
        let mut pending = vec![(canonical_root.clone(), String::new(), Vec::<PathBuf>::new())];
        // Directories read, bounded like files so links fanning out cannot walk forever.
        let mut directories_read = 0usize;

        while let Some((directory, relative, ancestors)) = pending.pop() {
            if ancestors.contains(&directory) {
                tracing::debug!(path = %directory.display(), "skipped: links back to an ancestor");
                continue;
            }
            directories_read += 1;
            if directories_read > MAX_FILES {
                return Err(StaticError::TooManyFiles {
                    root: root.to_path_buf(),
                    limit: MAX_FILES,
                });
            }
            let mut lineage = ancestors;
            lineage.push(directory.clone());
            let entries =
                std::fs::read_dir(&directory).map_err(|cause| io_error(&directory, cause))?;
            for entry in entries {
                let entry = entry.map_err(|cause| io_error(&directory, cause))?;
                let path = entry.path();
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    tracing::warn!(path = %path.display(), "skipped: the name is not UTF-8");
                    continue;
                };
                if name.starts_with('.') {
                    tracing::debug!(path = %path.display(), "skipped: hidden");
                    continue;
                }
                let child = match relative.as_str() {
                    "" => name,
                    parent => format!("{parent}/{name}"),
                };

                let link = entry
                    .file_type()
                    .map_err(|cause| io_error(&path, cause))?
                    .is_symlink();
                // Following a link means asking where it really goes; one that leaves the folder
                // would publish whatever it points at.
                let target = if link {
                    match path.canonicalize() {
                        Ok(target) if target.starts_with(&canonical_root) => target,
                        Ok(_) => {
                            tracing::warn!(path = %path.display(), "skipped: links outside the folder");
                            continue;
                        }
                        Err(cause) => {
                            tracing::warn!(path = %path.display(), %cause, "skipped: a broken link");
                            continue;
                        }
                    }
                } else {
                    path.clone()
                };
                let metadata =
                    std::fs::metadata(&target).map_err(|cause| io_error(&path, cause))?;

                if metadata.is_dir() {
                    pending.push((
                        target.canonicalize().unwrap_or(target),
                        child,
                        lineage.clone(),
                    ));
                    continue;
                }
                if !metadata.is_file() {
                    tracing::warn!(path = %path.display(), "skipped: not a regular file");
                    continue;
                }

                if snapshot.files.len() >= MAX_FILES {
                    return Err(StaticError::TooManyFiles {
                        root: root.to_path_buf(),
                        limit: MAX_FILES,
                    });
                }
                // Checked against the size on disk before reading, so an enormous file fails
                // without first being read into memory.
                if snapshot.bytes.saturating_add(metadata.len()) > max_bytes {
                    return Err(StaticError::TooLarge {
                        root: root.to_path_buf(),
                        limit: max_bytes,
                    });
                }
                let body = std::fs::read(&target).map_err(|cause| io_error(&path, cause))?;
                snapshot.bytes += body.len() as u64;
                if snapshot.bytes > max_bytes {
                    return Err(StaticError::TooLarge {
                        root: root.to_path_buf(),
                        limit: max_bytes,
                    });
                }

                if child == INDEX || child.ends_with("/index.html") {
                    let directory = child.strip_suffix(INDEX).unwrap_or_default();
                    snapshot
                        .directories
                        .insert(directory.trim_end_matches('/').to_string());
                }
                let asset = Asset {
                    content_type: HeaderValue::from_static(content_type(&child)),
                    etag: etag(&body),
                    last_modified: metadata
                        .modified()
                        .ok()
                        .and_then(|time| HeaderValue::from_str(&http_date(time)).ok()),
                    body: Bytes::from(body),
                };
                snapshot.files.insert(child, asset);
            }
        }
        Ok(snapshot)
    }

    /// Fails if any path this snapshot serves is one `catalog` answers.
    ///
    /// Withheld operations count: `--persist` decides what is reachable, never whether a
    /// configuration is valid, so adding the flag must not turn a server that starts into one
    /// that refuses to.
    pub fn check(&self, catalog: &Catalog) -> Result<(), StaticError> {
        let collections: HashSet<&str> = catalog
            .collections()
            .iter()
            .map(|collection| collection.name())
            .collect();
        let paths: HashSet<&str> = catalog
            .operations()
            .iter()
            .map(|operation| operation.path())
            .filter(|path| !path.contains('/'))
            .chain(collections.iter().copied())
            .chain(RESERVED.iter().copied())
            .collect();

        let mut clashes: Vec<String> = self
            .files
            .keys()
            .map(String::as_str)
            .chain(
                self.directories
                    .iter()
                    .map(String::as_str)
                    .filter(|d| !d.is_empty()),
            )
            .filter(|served| match served.split_once('/') {
                // `/name` is answered by a predicate, a collection's list or the router itself.
                None => paths.contains(served),
                // `/name/…` is answered by a collection's members.
                Some((first, _)) => collections.contains(first),
            })
            .map(|served| format!("/{served}"))
            .collect();
        if clashes.is_empty() {
            return Ok(());
        }
        clashes.sort();
        clashes.dedup();
        Err(StaticError::Clash(clashes))
    }

    /// Answers a request for `uri`, or `None` if the snapshot has nothing at that path — in which
    /// case the caller answers with its own 404.
    pub(super) fn respond(
        &self,
        method: &Method,
        uri: &Uri,
        headers: &HeaderMap,
    ) -> Option<Response> {
        enum Found<'a> {
            File(&'a Asset),
            Directory,
        }
        let raw = uri.path();
        // `/` belongs to the index handler, which serves the root `index.html` itself.
        let path = decode(raw).filter(|path| !path.is_empty())?;
        let found = match path.strip_suffix('/') {
            Some(directory) => self
                .directories
                .contains(directory)
                .then(|| self.files.get(&index_of(directory)))
                .flatten()
                .map(Found::File)?,
            None => match self.files.get(path.as_str()) {
                Some(asset) => Found::File(asset),
                None if self.directories.contains(path.as_str()) => Found::Directory,
                None => return None,
            },
        };

        if *method != Method::GET && *method != Method::HEAD {
            return Some(
                Problem::new(
                    Kind::MethodNotAllowed,
                    format!("{raw} is a static file; try GET, HEAD"),
                )
                .with("allowed", serde_json::json!("GET, HEAD"))
                .with_header(header::ALLOW, "GET, HEAD")
                .into_response(),
            );
        }

        Some(match found {
            Found::File(asset) => serve(asset, headers),
            // Relative links in `docs/index.html` resolve against `/docs/`, not `/`, so the page
            // is only ever served from the address that makes them work.
            Found::Directory => {
                let location = match uri.query() {
                    Some(query) => format!("{raw}/?{query}"),
                    None => format!("{raw}/"),
                };
                (
                    StatusCode::PERMANENT_REDIRECT,
                    [(header::LOCATION, location)],
                )
                    .into_response()
            }
        })
    }

    /// Answers with the root `index.html`, if there is one.
    pub(super) fn index(&self, headers: &HeaderMap) -> Option<Response> {
        self.files.get(INDEX).map(|asset| serve(asset, headers))
    }
}

/// The relative path of a directory's index file.
fn index_of(directory: &str) -> String {
    match directory {
        "" => INDEX.to_string(),
        directory => format!("{directory}/{INDEX}"),
    }
}

/// A request path as a snapshot key, or `None` for one that cannot name a file in it.
///
/// Nothing here is needed to stay inside the folder — the snapshot holds only what the walk
/// found — but refusing these up front keeps a lookup from ever being asked an odd question.
fn decode(raw: &str) -> Option<String> {
    let raw = raw.strip_prefix('/')?;
    let (body, slash) = match raw.strip_suffix('/') {
        Some(body) => (body, "/"),
        None => (raw, ""),
    };
    if body.is_empty() {
        // `/` itself, but not `//`.
        return slash.is_empty().then(String::new);
    }
    // Split before decoding, as `service::coerce::key_segments` does for a collection key: `%2F`
    // is a character in one segment, never a separator, so `/a%2Fb` cannot alias `/a/b`. No
    // file name contains `/`, so such a segment names nothing.
    let mut segments = Vec::new();
    for segment in body.split('/') {
        let segment = percent_decode_str(segment).decode_utf8().ok()?;
        if segment.is_empty() || segment.starts_with('.') || segment.contains(['/', '\\', '\0']) {
            return None;
        }
        segments.push(segment);
    }
    Some(segments.join("/") + slash)
}

/// A file's response: the body, or a 304 if the client's copy is current.
fn serve(asset: &Asset, headers: &HeaderMap) -> Response {
    // `If-None-Match` wins over `If-Modified-Since` whenever both are sent (RFC 9110 §13.2.2).
    let fresh = match headers.get(header::IF_NONE_MATCH) {
        Some(tags) => tags.to_str().is_ok_and(|tags| {
            tags.split(',').any(|tag| {
                let tag = tag.trim();
                tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == asset.etag
            })
        }),
        // Compared as text: a browser echoes the value it was given, and a date that differs in
        // any way is not one this server sent for these bytes.
        None => asset
            .last_modified
            .as_ref()
            .is_some_and(|modified| headers.get(header::IF_MODIFIED_SINCE) == Some(modified)),
    };

    let mut response = if fresh {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        let mut response = Response::new(Body::from(asset.body.clone()));
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, asset.content_type.clone());
        response
    };
    let headers = response.headers_mut();
    headers.insert(header::ETAG, asset.etag.clone());
    if let Some(modified) = &asset.last_modified {
        headers.insert(header::LAST_MODIFIED, modified.clone());
    }
    // Always revalidate: an unchanged file costs one round trip with an empty body, and a reload
    // is picked up on the very next request.
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // There is no authentication, so a page that may be framed by any site is a page any site
    // can trick a visitor into clicking through.
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("frame-ancestors 'none'"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

/// A strong validator for `body`: its length and a 64-bit hash. Only ever compared with a value
/// this process handed out, so the hash need not be stable across Rust releases — a changed tag
/// after an upgrade costs one full response.
fn etag(body: &[u8]) -> HeaderValue {
    let mut hasher = std::hash::DefaultHasher::new();
    body.hash(&mut hasher);
    let tag = format!("\"{:x}-{:016x}\"", body.len(), hasher.finish());
    HeaderValue::from_str(&tag).expect("a hex ETag is a valid header value")
}

/// The media type for a file, by extension. Unknown types are served as opaque bytes, which with
/// `nosniff` a browser will neither render nor run.
fn content_type(path: &str) -> &'static str {
    let extension = path
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "txt" => "text/plain; charset=utf-8",
        "md" => "text/markdown; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "pdf" => "application/pdf",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "pl" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// `time` as an HTTP date (RFC 9110 §5.6.7), e.g. `Sun, 06 Nov 1994 08:49:37 GMT`.
fn http_date(time: SystemTime) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let days = seconds / 86_400;
    let (hour, minute, second) = (seconds % 86_400 / 3600, seconds % 3600 / 60, seconds % 60);

    // Days since 1970-01-01 to a civil date (Howard Hinnant's `civil_from_days`).
    let shifted = days as i64 + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);

    format!(
        "{}, {day:02} {} {year} {hour:02}:{minute:02}:{second:02} GMT",
        DAYS[(days % 7) as usize],
        MONTHS[(month - 1) as usize],
    )
}

/// Why a folder could not be served.
#[derive(Debug)]
pub enum StaticError {
    Io {
        path: PathBuf,
        cause: io::Error,
    },
    NotADirectory(PathBuf),
    TooManyFiles {
        root: PathBuf,
        limit: usize,
    },
    TooLarge {
        root: PathBuf,
        limit: u64,
    },
    /// These paths are both files and something the API answers.
    Clash(Vec<String>),
}

impl fmt::Display for StaticError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StaticError::Io { path, cause } => write!(f, "cannot read {}: {cause}", path.display()),
            StaticError::NotADirectory(path) => {
                write!(f, "--static {} is not a directory", path.display())
            }
            StaticError::TooManyFiles { root, limit } => write!(
                f,
                "{} holds more than {limit} files; point --static at the frontend's own folder",
                root.display()
            ),
            StaticError::TooLarge { root, limit } => write!(
                f,
                "{} holds more than {limit} bytes; raise --static-max-bytes if that is intended",
                root.display()
            ),
            StaticError::Clash(paths) => write!(
                f,
                "static files clash with the API at {}; rename the file or the predicate",
                paths.join(", ")
            ),
        }
    }
}

impl std::error::Error for StaticError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StaticError::Io { cause, .. } => Some(cause),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn http_dates_match_the_rfc_example() {
        let time = UNIX_EPOCH + Duration::from_secs(784_111_777);
        assert_eq!(http_date(time), "Sun, 06 Nov 1994 08:49:37 GMT");
        assert_eq!(http_date(UNIX_EPOCH), "Thu, 01 Jan 1970 00:00:00 GMT");
        // A leap day, to exercise the month arithmetic.
        let leap = UNIX_EPOCH + Duration::from_secs(951_782_400);
        assert_eq!(http_date(leap), "Tue, 29 Feb 2000 00:00:00 GMT");
    }

    #[test]
    fn odd_paths_name_nothing() {
        assert_eq!(decode("/app.js").as_deref(), Some("app.js"));
        assert_eq!(decode("/docs/").as_deref(), Some("docs/"));
        assert_eq!(decode("/a%20b.js").as_deref(), Some("a b.js"));
        assert_eq!(decode("/").as_deref(), Some(""));
        for raw in [
            "/../x",
            "/a%2Fb",
            "//",
            "/a/../b",
            "/%2e%2e/x",
            "/.env",
            "/a//b",
            "/a%5Cb",
            "/a%00",
            "/%ff",
        ] {
            assert_eq!(decode(raw), None, "{raw}");
        }
    }

    #[test]
    fn content_types_carry_a_charset_for_text() {
        assert_eq!(content_type("index.HTML"), "text/html; charset=utf-8");
        assert_eq!(content_type("app.mjs"), "text/javascript; charset=utf-8");
        assert_eq!(content_type("logo.svg"), "image/svg+xml");
        assert_eq!(content_type("Makefile"), "application/octet-stream");
        assert_eq!(content_type("archive.tar.zst"), "application/octet-stream");
    }

    #[test]
    fn etags_are_quoted_and_change_with_the_bytes() {
        let a = etag(b"one");
        assert!(a.to_str().unwrap().starts_with('"'));
        assert_ne!(a, etag(b"two"));
        assert_eq!(a, etag(b"one"));
    }
}
