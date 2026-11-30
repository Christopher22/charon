//! `charon http --static DIR`: a folder served beside the REST interface.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::{Method, StatusCode};
use axum_test::TestServer;
use charon::http::assets::{StaticError, StaticFiles};
use charon::service::{Config, Service, StartupError};

use common::{Scratch, service};

/// A folder written for one test, removed when it ends.
struct Folder(PathBuf);

impl Folder {
    fn new(label: &str, files: &[(&str, &str)]) -> Self {
        let root =
            std::env::temp_dir().join(format!("charon_static_{label}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let folder = Folder(root);
        for (path, content) in files {
            folder.write(path, content);
        }
        folder
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const SITE: &[(&str, &str)] = &[
    ("index.html", "<!doctype html><title>home</title>"),
    ("app.js", "console.log('hi')"),
    ("assets/style.css", "body {}"),
    ("docs/index.html", "<p>docs</p>"),
    (".env", "SECRET=1"),
    (".git/config", "[core]"),
    ("assets/.hidden.js", "nope"),
];

/// Every `Vary` value on a response, however many header lines carry them.
fn vary(response: &axum_test::TestResponse) -> Vec<String> {
    response
        .iter_headers_by_name("vary")
        .flat_map(|value| {
            value
                .to_str()
                .unwrap()
                .split(',')
                .map(|v| v.trim().to_string())
                .collect::<Vec<_>>()
        })
        .collect()
}

/// A server over `api_test.pl` with `files` checked and served, as `charon http` does it.
fn server_with(files: &Folder) -> TestServer {
    let service = service("api_test.pl");
    let files = Arc::new(StaticFiles::load(files.path(), 1 << 20).unwrap());
    files.check(&service.catalog()).unwrap();
    files.guard(&service);
    TestServer::new(charon::http::routes_with_files(service, files))
}

#[tokio::test]
async fn a_file_is_served_with_validators_and_security_headers() {
    let folder = Folder::new("headers", SITE);
    let server = server_with(&folder);

    let response = server.get("/app.js").await;
    assert_eq!(response.status_code(), StatusCode::OK);
    assert_eq!(response.text(), "console.log('hi')");
    assert_eq!(
        response.header("content-type"),
        "text/javascript; charset=utf-8"
    );
    assert_eq!(response.header("cache-control"), "no-cache");
    assert_eq!(response.header("x-content-type-options"), "nosniff");
    assert_eq!(
        response.header("content-security-policy"),
        "frame-ancestors 'none'"
    );
    assert_eq!(response.header("referrer-policy"), "no-referrer");
    assert!(response.header("etag").to_str().unwrap().starts_with('"'));
    assert!(response.maybe_header("last-modified").is_some());
}

#[tokio::test]
async fn a_current_copy_is_answered_with_304() {
    let folder = Folder::new("conditional", SITE);
    let server = server_with(&folder);

    let first = server.get("/assets/style.css").await;
    let etag = first.header("etag").to_str().unwrap().to_string();
    let modified = first.header("last-modified").to_str().unwrap().to_string();

    let again = server
        .get("/assets/style.css")
        .add_header("if-none-match", &etag)
        .await;
    assert_eq!(again.status_code(), StatusCode::NOT_MODIFIED);
    assert_eq!(again.text(), "");
    assert_eq!(again.header("etag"), etag.as_str());

    let by_date = server
        .get("/assets/style.css")
        .add_header("if-modified-since", &modified)
        .await;
    assert_eq!(by_date.status_code(), StatusCode::NOT_MODIFIED);

    // A non-matching tag wins over a matching date.
    let stale = server
        .get("/assets/style.css")
        .add_header("if-none-match", "\"other\"")
        .add_header("if-modified-since", &modified)
        .await;
    assert_eq!(stale.status_code(), StatusCode::OK);
}

#[tokio::test]
async fn the_api_answers_its_own_paths() {
    let folder = Folder::new("api_first", SITE);
    let server = server_with(&folder);

    let colors = server.get("/color").await;
    assert_eq!(colors.status_code(), StatusCode::OK);
    assert_eq!(colors.header("content-type"), "application/json");
    assert_eq!(
        server.get("/openapi.json").await.status_code(),
        StatusCode::OK
    );
    assert_eq!(server.get("/memos").await.status_code(), StatusCode::OK);

    // Nothing at all: the API's own 404.
    let missing = server.get("/nothing.js").await;
    assert_eq!(missing.status_code(), StatusCode::NOT_FOUND);
    assert_eq!(missing.header("content-type"), "application/problem+json");
}

#[tokio::test]
async fn the_root_serves_the_page_unless_json_was_asked_for() {
    let folder = Folder::new("root", SITE);
    let server = server_with(&folder);

    let page = server
        .get("/")
        .add_header("accept", "text/html,application/xhtml+xml,*/*;q=0.8")
        .await;
    assert_eq!(page.text(), "<!doctype html><title>home</title>");
    assert_eq!(vary(&page), ["accept", "origin"]);

    let index = server
        .get("/")
        .add_header("accept", "application/json")
        .await;
    assert_eq!(index.header("content-type"), "application/json");
    assert!(index.json::<serde_json::Value>()["operations"].is_array());
    assert_eq!(vary(&index), ["accept", "origin"]);

    // Without an index page, `/` is the JSON index for everyone, and does not vary.
    let bare = Folder::new("root_bare", &[("app.js", "")]);
    let response = server_with(&bare)
        .get("/")
        .add_header("accept", "text/html")
        .await;
    assert_eq!(response.header("content-type"), "application/json");
    assert_eq!(vary(&response), ["origin"]);
}

#[tokio::test]
async fn a_directory_redirects_to_its_slash_and_serves_its_index() {
    let folder = Folder::new("directories", SITE);
    let server = server_with(&folder);

    let redirect = server.get("/docs").await;
    assert_eq!(redirect.status_code(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(redirect.header("location"), "/docs/");
    let with_query = server.get("/docs?x=1").await;
    assert_eq!(with_query.header("location"), "/docs/?x=1");

    let page = server.get("/docs/").await;
    assert_eq!(page.status_code(), StatusCode::OK);
    assert_eq!(page.text(), "<p>docs</p>");

    // No index, no listing.
    assert_eq!(
        server.get("/assets/").await.status_code(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        server.get("/assets").await.status_code(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn hidden_files_and_odd_paths_are_never_served() {
    let folder = Folder::new("hidden", SITE);
    let server = server_with(&folder);

    // `..` and `%2e%2e` are not here: the client normalises them away before sending, so they
    // are pinned by the unit tests of `decode` instead.
    for path in [
        "/.env",
        "/.git/config",
        "/assets/.hidden.js",
        "/assets%2Fstyle.css",
        "/assets//style.css",
    ] {
        let response = server.get(path).await;
        assert_eq!(response.status_code(), StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn only_get_and_head_reach_a_file() {
    let folder = Folder::new("methods", SITE);
    let server = server_with(&folder);

    let post = server.post("/app.js").await;
    assert_eq!(post.status_code(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(post.header("allow"), "GET, HEAD");
    assert_eq!(post.header("content-type"), "application/problem+json");

    let delete = server.delete("/assets/style.css").await;
    assert_eq!(delete.status_code(), StatusCode::METHOD_NOT_ALLOWED);

    let head = server.method(Method::HEAD, "/app.js").await;
    assert_eq!(head.status_code(), StatusCode::OK);
    assert_eq!(head.text(), "");
    assert_eq!(
        head.header("content-type"),
        "text/javascript; charset=utf-8"
    );
}

#[test]
fn a_file_the_api_also_answers_is_refused() {
    let catalog = service("api_test.pl").catalog();
    for (path, clash) in [
        ("color", "/color"),
        // A collection's members.
        ("memos/readme.txt", "/memos/readme.txt"),
        // A withheld operation still owns its path: `post_note` without --persist.
        ("note", "/note"),
        // A directory whose `/docs` redirect would answer for a predicate.
        ("ready/index.html", "/ready"),
        ("openapi.json", "/openapi.json"),
    ] {
        let folder = Folder::new("clash", &[(path, "x"), ("fine.js", "")]);
        let files = StaticFiles::load(folder.path(), 1 << 20).unwrap();
        match files.check(&catalog) {
            Err(StaticError::Clash(paths)) => {
                assert!(paths.contains(&clash.to_string()), "{paths:?}")
            }
            other => panic!("{path}: expected a clash, got {other:?}"),
        }
    }

    // A file under a predicate's name, but not at it, is not answered by the API.
    let folder = Folder::new("no_clash", &[("color/swatch.png", "x")]);
    let files = StaticFiles::load(folder.path(), 1 << 20).unwrap();
    files.check(&catalog).unwrap();
}

#[test]
fn a_folder_too_large_is_refused() {
    let folder = Folder::new(
        "large",
        &[("a.bin", &"x".repeat(600)), ("b.bin", &"x".repeat(600))],
    );
    assert!(matches!(
        StaticFiles::load(folder.path(), 1000),
        Err(StaticError::TooLarge { .. })
    ));
    assert!(StaticFiles::load(folder.path(), 1200).is_ok());
    assert!(matches!(
        StaticFiles::load(folder.path().join("a.bin"), 1 << 20),
        Err(StaticError::NotADirectory(_))
    ));
    assert!(matches!(
        StaticFiles::load(folder.path().join("missing"), 1 << 20),
        Err(StaticError::Io { .. })
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn symlinks_are_followed_only_inside_the_folder() {
    let outside = Folder::new("outside", &[("secret.txt", "secret")]);
    let folder = Folder::new("links", &[("real/page.html", "page")]);
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        folder.path().join("leak.txt"),
    )
    .unwrap();
    std::os::unix::fs::symlink(outside.path(), folder.path().join("leakdir")).unwrap();
    std::os::unix::fs::symlink(folder.path().join("real"), folder.path().join("alias")).unwrap();
    // A loop must not hang the walk.
    std::os::unix::fs::symlink(folder.path(), folder.path().join("real/loop")).unwrap();

    let server = server_with(&folder);
    assert_eq!(
        server.get("/leak.txt").await.status_code(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        server.get("/leakdir/secret.txt").await.status_code(),
        StatusCode::NOT_FOUND
    );
    // Both names for one directory are served, whichever `read_dir` happens to list first.
    assert_eq!(server.get("/alias/page.html").await.text(), "page");
    assert_eq!(server.get("/real/page.html").await.text(), "page");
}

const SMALL: &str = "%! get_hello(-Greeting:atom) is det.\nget_hello(hi).\n";
const CLASHING: &str = "%! get_hello(-Greeting:atom) is det.\nget_hello(hi).\n\
                        %! get_app(-X:atom) is det.\nget_app(x).\n";

#[tokio::test]
async fn a_reload_swaps_folder_and_catalog_together_or_not_at_all() {
    let scratch = Scratch::new("static_reload", SMALL);
    let folder = Folder::new("reload", &[("app", "v1")]);
    let service = Arc::new(Service::open(&scratch.0, Config::default()).unwrap());
    let files = Arc::new(StaticFiles::load(folder.path(), 1 << 20).unwrap());
    files.check(&service.catalog()).unwrap();
    files.guard(&service);
    let server = TestServer::new(charon::http::routes_with_files(
        Arc::clone(&service),
        Arc::clone(&files),
    ));

    // An edit to a file is picked up by a reload.
    folder.write("app", "v2");
    files.reload(&service).unwrap();
    assert_eq!(server.get("/app").await.text(), "v2");

    // A knowledge base that now claims `/app`: refused, and neither half moves.
    scratch.rewrite(CLASHING);
    folder.write("app", "v3");
    assert!(matches!(
        files.reload(&service),
        Err(StartupError::Refused(_))
    ));
    assert_eq!(server.get("/app").await.text(), "v2");
    assert!(service.catalog().find("get_app").is_none());

    // A reload of the knowledge base alone — as after a timeout — is guarded too.
    assert!(matches!(service.reload(), Err(StartupError::Refused(_))));
    assert!(service.catalog().find("get_app").is_none());

    // Once the file is gone, both changes land together.
    fs::remove_file(folder.path().join("app")).unwrap();
    files.reload(&service).unwrap();
    assert!(service.catalog().find("get_app").is_some());
    assert_eq!(
        server.get("/app").await.header("content-type"),
        "application/json"
    );
}
