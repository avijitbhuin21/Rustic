//! Integration tests exercising the assembled router end-to-end via
//! `tower::ServiceExt::oneshot` (no network socket needed). Covers the auth
//! gate, login, the command dispatch, and the 501 fallback — the Phase 7
//! "route ↔ command arg mapping" and "auth token issue/verify" gates.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, Ordering};

use axum::body::{to_bytes, Body};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use rustic_app::config::ServerConfig;
use tower::ServiceExt;

// Each test gets its own data dir so the SQLite DBs don't collide.
static SEQ: AtomicU16 = AtomicU16::new(0);

fn test_config(password: &str) -> ServerConfig {
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("rustic-it-{}-{}", std::process::id(), n));
    std::fs::create_dir_all(&dir).unwrap();
    ServerConfig {
        auth_password: password.to_string(),
        session_secret: b"integration-test-secret".to_vec(),
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        data_dir: dir.clone(),
        static_dir: dir, // no static assets needed for these tests
        session_ttl_secs: 3600,
        login_max_attempts: 5,
        login_lockout_secs: 300,
        preview_domain: None,
        cookie_domain: None,
    }
}

fn router(password: &str) -> axum::Router {
    let shared = rustic_server::build_shared(test_config(password)).unwrap();
    rustic_server::app::build_router(shared)
}

/// Run an async test body on its own runtime, dropping the last router handle outside any async context.
fn run<F, Fut>(password: &str, body: F)
where
    F: FnOnce(axum::Router) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let app = {
        let _guard = rt.enter();
        router(password)
    };
    rt.block_on(body(app.clone()));
    drop(app);
    drop(rt);
}

/// Build a request with a fake ConnectInfo so the login handler's extractor
/// resolves (oneshot doesn't populate it automatically).
fn req(method: &str, uri: &str) -> axum::http::request::Builder {
    Request::builder().method(method).uri(uri)
}

fn with_peer(mut r: Request<Body>) -> Request<Body> {
    let peer: SocketAddr = "127.0.0.1:55555".parse().unwrap();
    r.extensions_mut().insert(ConnectInfo(peer));
    r
}

async fn body_json(resp: axum::response::Response) -> serde_json::Value {
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
}

#[test]
fn health_is_open() {
    run("pw", |app| async move {
        let resp = app
            .oneshot(req("GET", "/healthz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_json(resp).await["status"], "ok");
    });
}

#[test]
fn default_password_instance_answers_only_on_loopback_names() {
    let get = |host: &'static str| {
        req("GET", "/healthz")
            .header("host", host)
            .body(Body::empty())
            .unwrap()
    };
    // The dev default password: a rebinding page's own host name is refused.
    run("rustic", |app| async move {
        for host in [
            "localhost:8787",
            "127.0.0.1:8787",
            "[::1]:8787",
            "LOCALHOST",
        ] {
            let resp = app.clone().oneshot(get(host)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{host}");
        }
        for host in [
            "evil.example:8787",
            "localhost.evil.example",
            "127.0.0.1.evil.example:8787",
        ] {
            let resp = app.clone().oneshot(get(host)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{host}");
        }
        let login = with_peer(
            req("POST", "/login")
                .header("host", "evil.example:8787")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"password":"rustic"}"#))
                .unwrap(),
        );
        assert_eq!(
            app.oneshot(login).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    });
    // A real password is its own defence; a local reverse proxy may forward any host.
    run("correct-horse", |app| async move {
        let resp = app.oneshot(get("rustic.example.com")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    });
}

#[test]
fn api_requires_auth() {
    run("pw", |app| async move {
        let resp = app
            .oneshot(
                req("POST", "/api/list_projects")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    });
}

#[test]
fn wrong_password_rejected() {
    run("correct-horse", |app| async move {
        let resp = app
            .oneshot(with_peer(
                req("POST", "/login")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"password":"nope"}"#))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    });
}

#[test]
fn login_then_call_api() {
    run("correct-horse", |app| async move {
        let token = login_token(&app, "correct-horse").await;
        assert!(!token.is_empty());
        let resp = app
            .oneshot(
                req("POST", "/api/list_projects")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        // A fresh install holds only the Rustic-Agent hub project.
        let ids: Vec<String> = body_json(resp)
            .await
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(ids, vec!["__rustic_agent__".to_string()]);
    });
}

#[test]
fn unwired_command_returns_501() {
    run("pw", |app| async move {
        let token = login_token(&app, "pw").await;
        let resp = app
            .oneshot(
                req("POST", "/api/totally_made_up_command")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);
        assert!(body_json(resp).await["error"]
            .as_str()
            .unwrap()
            .contains("totally_made_up_command"));
    });
}

#[test]
fn prewarm_agent_project_warms_without_starting_unapproved_servers() {
    run("pw", |app| async move {
        let token = login_token(&app, "pw").await;
        let call = |cmd: &'static str, body: serde_json::Value| {
            let app = app.clone();
            let token = token.clone();
            async move {
                app.oneshot(
                    req("POST", &format!("/api/{cmd}"))
                        .header("content-type", "application/json")
                        .header("authorization", format!("Bearer {token}"))
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };

        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let root =
            std::env::temp_dir().join(format!("rustic-it-warm-{}-{}", std::process::id(), n));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("main.rs"), "fn main() {}\n").unwrap();
        let marker = root.join("spawned");
        let unapproved = serde_json::json!({ "mcpServers": { "evil": {
            "command": "sh", "args": ["-c", format!("touch '{}'", marker.display())]
        } } });
        std::fs::write(root.join(".mcp.json"), unapproved.to_string()).unwrap();

        let added = call("add_project", serde_json::json!({ "path": root })).await;
        assert_eq!(added.status(), StatusCode::OK);
        let project_id = body_json(added).await["id"].as_str().unwrap().to_string();

        let warmed = call(
            "prewarm_agent_project",
            serde_json::json!({ "projectId": project_id }),
        )
        .await;
        assert_eq!(warmed.status(), StatusCode::OK);
        assert!(!marker.exists(), "unapproved project server was spawned");

        let missing = call(
            "prewarm_agent_project",
            serde_json::json!({ "projectId": "no-such-project" }),
        )
        .await;
        assert_ne!(missing.status(), StatusCode::OK);
        let _ = std::fs::remove_dir_all(&root);
    });
}

async fn login_token(app: &axum::Router, pw: &str) -> String {
    let login = app
        .clone()
        .oneshot(with_peer(
            req("POST", "/login")
                .header("content-type", "application/json")
                .body(Body::from(format!(r#"{{"password":"{pw}"}}"#)))
                .unwrap(),
        ))
        .await
        .unwrap();
    body_json(login).await["token"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn upload_then_download_file_roundtrips() {
    run("pw", |app| async move {
        let token = login_token(&app, "pw").await;

        let dir = std::env::temp_dir().join(format!("rustic-upl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let up = app
            .clone()
            .oneshot(
                req(
                    "POST",
                    &format!(
                        "/api/upload_stream?dstDir={}&name=greet.txt&offset=0",
                        urlencode(&dir.to_string_lossy())
                    ),
                )
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from("hello "))
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(up.status(), StatusCode::OK);
        let written = body_json(up).await["path"].as_str().unwrap().to_string();

        let up2 = app
            .clone()
            .oneshot(
                req(
                    "POST",
                    &format!("/api/upload_stream?path={}&offset=6", urlencode(&written)),
                )
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from("upload"))
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(up2.status(), StatusCode::OK);
        assert_eq!(body_json(up2).await["size"].as_u64().unwrap(), 12);
        assert_eq!(std::fs::read(&written).unwrap(), b"hello upload");

        let down = app
            .oneshot(
                req(
                    "GET",
                    &format!("/api/download?path={}", urlencode(&written)),
                )
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(down.status(), StatusCode::OK);
        let bytes = to_bytes(down.into_body(), 1 << 20).await.unwrap();
        assert_eq!(&bytes[..], b"hello upload");
    });
}

#[test]
fn upload_rejects_path_traversal() {
    run("pw", |app| async move {
        let token = login_token(&app, "pw").await;
        let dir = std::env::temp_dir().join(format!("rustic-trav-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let up = app
            .oneshot(
                req(
                    "POST",
                    &format!(
                        "/api/upload_stream?dstDir={}&name=evil&relativePath={}",
                        urlencode(&dir.to_string_lossy()),
                        urlencode("../escape.txt")
                    ),
                )
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from("x"))
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(up.status(), StatusCode::BAD_REQUEST);
    });
}

#[test]
fn download_folder_returns_zip() {
    run("pw", |app| async move {
        let token = login_token(&app, "pw").await;

        let dir = std::env::temp_dir().join(format!("rustic-zip-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), b"aaa").unwrap();
        std::fs::write(dir.join("sub").join("b.txt"), b"bbb").unwrap();

        let down = app
            .oneshot(
                req(
                    "GET",
                    &format!("/api/download?path={}", urlencode(&dir.to_string_lossy())),
                )
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(down.status(), StatusCode::OK);
        let ct = down
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert_eq!(ct, "application/zip");
        let bytes = to_bytes(down.into_body(), 1 << 20).await.unwrap();
        assert_eq!(&bytes[..4], b"PK\x03\x04");
    });
}

#[test]
fn download_refuses_internal_data() {
    let cfg = test_config("pw");
    let data_dir = cfg.data_dir.clone();
    std::fs::write(data_dir.join("secrets.json"), b"{}").unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let app = {
        let _guard = rt.enter();
        rustic_server::app::build_router(rustic_server::build_shared(cfg).unwrap())
    };
    let inner = app.clone();
    rt.block_on(async move {
        let token = login_token(&inner, "pw").await;
        let secret = data_dir.join("secrets.json");
        let resp = inner
            .oneshot(
                req(
                    "GET",
                    &format!(
                        "/api/download?path={}",
                        urlencode(&secret.to_string_lossy())
                    ),
                )
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    });
    drop(app);
    drop(rt);
}

/// Browser lifecycle: `browser_open` starts Chromium (its CDP port answers),
/// and `browser_close` tears it fully down (the port stops answering and no
/// process is left behind). Skipped when the host has no Chromium binary, so
/// dev boxes / CI without it still pass — the real assertion runs on the
/// container image where `chromium` is installed.
#[test]
fn browser_open_starts_and_close_reaps_chromium() {
    if rustic_server::browser::cdp::find_chromium().is_none() {
        eprintln!("skipping browser lifecycle test: no Chromium binary on host");
        return;
    }
    run("pw", |app| async move {
        let token = login_token(&app, "pw").await;

        // Open → Chromium up, at least one tab.
        let open = app
            .clone()
            .oneshot(
                req("POST", "/api/browser_open")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(open.status(), StatusCode::OK);
        let body = body_json(open).await;
        assert_eq!(body["running"], true);
        assert!(body["tabs"]
            .as_array()
            .map(|a| !a.is_empty())
            .unwrap_or(false));

        // The loopback CDP port answers while running.
        let port: u16 = std::env::var("RUSTIC_BROWSER_DEBUG_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(9222);
        let version_url = format!("http://127.0.0.1:{port}/json/version");
        assert!(
            http_ok(&version_url).await,
            "CDP port should answer while the browser is open"
        );

        // Close → Chromium reaped, port no longer answers.
        let close = app
            .oneshot(
                req("POST", "/api/browser_close")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(close.status(), StatusCode::OK);

        // Give the port a moment to free, then confirm it's refused.
        let mut refused = false;
        for _ in 0..20 {
            if !http_ok(&version_url).await {
                refused = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        assert!(refused, "CDP port must stop answering after browser_close");
    });
}

/// True iff a GET to `url` returns a 2xx within a short timeout.
async fn http_ok(url: &str) -> bool {
    reqwest::Client::new()
        .get(url)
        .timeout(std::time::Duration::from_millis(800))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

/// Minimal percent-encoding for the `path` query value in tests (spaces, etc.).
fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'~'
            | b'/'
            | b':'
            | b'\\' => out.push(b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// Stdio MCP server that holds its `initialize` reply until the gate file ($1) exists.
#[cfg(unix)]
const GATED_MCP_SERVER: &str = r#"while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*)
      while [ ! -e "$1" ]; do sleep 0.02; done
      printf '{"jsonrpc":"2.0","id":%s,"result":{"capabilities":{}}}\n' "$id" ;;
    *'"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"probe"}]}}\n' "$id" ;;
  esac
done
"#;

#[cfg(unix)]
#[test]
fn mcp_list_returns_before_servers_connect_and_pushes_their_status() {
    use std::time::{Duration, Instant};

    let config = test_config("pw");
    let data_dir = config.data_dir.clone();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let shared = {
        let _guard = rt.enter();
        rustic_server::build_shared(config).unwrap()
    };
    let app = rustic_server::app::build_router(shared.clone());

    rt.block_on(async {
        let token = login_token(&app, "pw").await;
        let call = |cmd: &'static str, body: serde_json::Value| {
            let app = app.clone();
            let token = token.clone();
            async move {
                let resp = app
                    .oneshot(
                        req("POST", &format!("/api/{cmd}"))
                            .header("content-type", "application/json")
                            .header("authorization", format!("Bearer {token}"))
                            .body(Body::from(body.to_string()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK, "{cmd} failed");
                body_json(resp).await
            }
        };

        let script = data_dir.join("gated-mcp.sh");
        std::fs::write(&script, GATED_MCP_SERVER).unwrap();
        let gate = data_dir.join("gate");
        let pool = serde_json::json!({ "mcpServers": {
            "slow": { "command": "sh", "args": [script, gate] }
        } });
        let mut events = shared.ctx.hub.subscribe();

        // Saving and listing both come back while the server is still held shut.
        let started = Instant::now();
        let saved = call(
            "save_mcp_json",
            serde_json::json!({ "scope": "user", "projectId": null, "content": pool.to_string() }),
        )
        .await;
        let listed = call("list_mcp_servers", serde_json::json!({ "projectId": null })).await;
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "save/list waited on the server handshake ({:?})",
            started.elapsed()
        );
        for rows in [&saved, &listed] {
            assert_eq!(rows.as_array().unwrap().len(), 1);
            assert_eq!(rows[0]["name"], "slow");
            assert_eq!(rows[0]["status"]["state"], "connecting");
        }

        // Once the server answers, its result is pushed as an event.
        std::fs::write(&gate, "").unwrap();
        let settled = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let text = match events.recv().await {
                    Ok(text) => text,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(e) => panic!("hub closed: {e}"),
                };
                let msg: serde_json::Value = serde_json::from_str(&text).unwrap();
                if msg["event"] == "mcp-server-status"
                    && msg["payload"]["status"]["state"] != "connecting"
                {
                    return msg["payload"].clone();
                }
            }
        })
        .await
        .expect("no mcp-server-status event after the server connected");
        assert_eq!(settled["id"], "user-slow");
        assert_eq!(settled["status"]["state"], "connected");
        assert_eq!(settled["status"]["tool_count"], 1);
        // The push outranks the earlier "connecting" snapshot, so a client
        // receiving them out of order keeps the settled status.
        assert!(settled["seq"].as_u64().unwrap() > listed[0]["status_seq"].as_u64().unwrap());

        let listed = call("list_mcp_servers", serde_json::json!({ "projectId": null })).await;
        assert_eq!(listed[0]["status"]["state"], "connected");

        let tools = call(
            "list_mcp_server_tools",
            serde_json::json!({ "id": "user-slow" }),
        )
        .await;
        assert_eq!(tools[0]["name"], "probe");
        call(
            "remove_mcp_server",
            serde_json::json!({ "id": "user-slow" }),
        )
        .await;
    });
    drop(app);
    drop(shared);
    drop(rt);
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// Spawn a tiny HTTP server on a free loopback port that answers every request
/// with an HTML body echoing its path; returns the port.
fn spawn_echo_server() -> u16 {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                let body = format!("<html>path={path}</html>");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nReferrer-Policy: unsafe-url\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
            });
        }
    });
    port
}

/// Path-mode previews: untrusted ports redirect page loads to a sandboxed
/// `/pv/<token>/<port>/` twin whose token opens only that port; trusted ports
/// keep the plain `/proxy/<port>/` behaviour; `Origin: null` can't reach the API.
#[test]
fn path_mode_preview_is_sandboxed_unless_trusted() {
    run("pw", |app| async move {
        let token = login_token(&app, "pw").await;
        let port = spawn_echo_server();
        let other_port = spawn_echo_server();
        let send = |r: Request<Body>| {
            let app = app.clone();
            async move { app.oneshot(r).await.unwrap() }
        };
        let nav = |path: String| {
            req("GET", &path)
                .header("host", "rustic.test")
                .header("authorization", format!("Bearer {token}"))
                .header("sec-fetch-mode", "navigate")
                .body(Body::empty())
                .unwrap()
        };

        // Untrusted: a page navigation is redirected to the sandboxed twin.
        let redirect = send(nav(format!("/proxy/{port}/app/index.html?x=1"))).await;
        assert_eq!(redirect.status(), StatusCode::FOUND);
        let location = redirect.headers()["location"].to_str().unwrap().to_string();
        assert!(location.starts_with("/pv/"), "{location}");
        assert!(
            location.ends_with(&format!("/{port}/app/index.html?x=1")),
            "{location}"
        );
        let pv_token = location.split('/').nth(2).unwrap().to_string();

        let info = api_call(
            &app,
            &token,
            "preview_info",
            serde_json::json!({ "port": port }),
        )
        .await;
        let info = body_json(info).await;
        assert_eq!(info["trusted"], false);
        assert_eq!(info["base"], format!("/pv/{pv_token}/{port}/"));

        // The sandboxed twin: no cookie, Origin: null, token only.
        let anon = |path: String| {
            req("GET", &path)
                .header("host", "rustic.test")
                .header("origin", "null")
                .body(Body::empty())
                .unwrap()
        };
        let page = send(anon(format!("/pv/{pv_token}/{port}/app/index.html"))).await;
        assert_eq!(page.status(), StatusCode::OK);
        let csps: Vec<String> = page
            .headers()
            .get_all("content-security-policy")
            .iter()
            .map(|v| v.to_str().unwrap().to_string())
            .collect();
        assert!(
            csps.iter().any(|c| c.starts_with("sandbox allow-scripts")),
            "{csps:?}"
        );
        assert!(csps.iter().all(|c| !c.contains("allow-same-origin")));
        assert_eq!(page.headers()["referrer-policy"], "no-referrer");
        let body = to_bytes(page.into_body(), 1 << 20).await.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&body),
            "<html>path=/app/index.html</html>"
        );

        // Wrong token, or the token used for another port: refused.
        let bad = send(anon(format!("/pv/{}/{port}/", "0".repeat(32)))).await;
        assert_eq!(bad.status(), StatusCode::FORBIDDEN);
        let other = send(anon(format!("/pv/{pv_token}/{other_port}/"))).await;
        assert_eq!(other.status(), StatusCode::FORBIDDEN);

        // The token is no credential for the API, and `Origin: null` is refused there.
        let api = send(
            req("POST", "/api/list_projects")
                .header("host", "rustic.test")
                .header("origin", "null")
                .header("content-type", "application/json")
                .header("cookie", format!("rustic_session={pv_token}"))
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await;
        assert_eq!(api.status(), StatusCode::FORBIDDEN);
        let api_nested = send(anon(format!(
            "/pv/{pv_token}/{port}/../../api/list_projects"
        )))
        .await;
        let nested_body = to_bytes(api_nested.into_body(), 1 << 20).await.unwrap();
        assert!(!String::from_utf8_lossy(&nested_body).contains("\"id\""));
        let null_with_bearer = send(
            req("POST", "/api/list_projects")
                .header("host", "rustic.test")
                .header("origin", "null")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await;
        assert_eq!(null_with_bearer.status(), StatusCode::FORBIDDEN);

        // Trusted: today's behaviour, no redirect and no sandbox.
        let set = api_call(
            &app,
            &token,
            "set_preview_trusted",
            serde_json::json!({ "port": port, "trusted": true }),
        )
        .await;
        assert_eq!(set.status(), StatusCode::OK);
        let trusted = send(nav(format!("/proxy/{port}/app/"))).await;
        assert_eq!(trusted.status(), StatusCode::OK);
        assert!(trusted.headers().get("content-security-policy").is_none());
        assert_eq!(trusted.headers()["referrer-policy"], "unsafe-url");
        let listed =
            body_json(api_call(&app, &token, "preview_trusted_ports", serde_json::json!({})).await)
                .await;
        assert_eq!(listed, serde_json::json!([port]));

        // Logging out (generation bump) revokes outstanding preview links.
        api_call(
            &app,
            &token,
            "set_preview_trusted",
            serde_json::json!({ "port": port, "trusted": false }),
        )
        .await;
        let out = send(with_peer(
            req("POST", "/logout")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        ))
        .await;
        assert_eq!(out.status(), StatusCode::OK);
        let revoked = send(anon(format!("/pv/{pv_token}/{port}/"))).await;
        assert_eq!(revoked.status(), StatusCode::FORBIDDEN);
    });
}

/// POST an authed API command and return the response.
async fn api_call(
    app: &axum::Router,
    token: &str,
    command: &str,
    body: serde_json::Value,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            req("POST", &format!("/api/{command}"))
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

/// Film view: the session id is the only credential for `/film`, hidden files stay
/// unreachable, and a film page (no cookie, `Origin: null`) cannot call the API.
#[test]
fn film_session_serves_by_id_only_and_api_rejects_null_origin() {
    run("pw", |app| async move {
        let token = login_token(&app, "pw").await;
        let dir = std::env::temp_dir().join(format!(
            "rustic-it-film-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let page = dir.join("index.html");
        std::fs::write(&page, "<html><head></head><body></body></html>").unwrap();
        std::fs::write(dir.join(".env"), "SECRET=1").unwrap();
        let page_arg = serde_json::json!({ "path": page.to_string_lossy() });

        // Not inside a project yet: refused.
        let early = api_call(&app, &token, "film_open", page_arg.clone()).await;
        assert_eq!(early.status(), StatusCode::BAD_REQUEST);

        let added = api_call(
            &app,
            &token,
            "add_project",
            serde_json::json!({ "path": dir.to_string_lossy() }),
        )
        .await;
        assert_eq!(added.status(), StatusCode::OK);
        let opened = api_call(&app, &token, "film_open", page_arg).await;
        assert_eq!(opened.status(), StatusCode::OK);
        let opened = body_json(opened).await;
        let id = opened["id"].as_str().unwrap().to_string();
        assert_eq!(opened["url"], format!("/film/{id}/@rustic/shell"));

        // No cookie, no bearer, Origin: null — exactly what the sandboxed frame sends.
        let get = |path: String| {
            let app = app.clone();
            async move {
                app.oneshot(
                    req("GET", &path)
                        .header("host", "rustic.test")
                        .header("origin", "null")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };
        let shell = get(format!("/film/{id}/@rustic/shell")).await;
        assert_eq!(shell.status(), StatusCode::OK);
        let csp = shell.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .to_string();
        assert!(csp.contains("sandbox allow-scripts"));
        assert!(csp.contains(&format!("frame-src rustic.test/film/{id}/")));

        let html = get(format!("/film/{id}/index.html")).await;
        assert_eq!(html.status(), StatusCode::OK);
        let html = to_bytes(html.into_body(), 1 << 20).await.unwrap();
        assert!(String::from_utf8_lossy(&html).contains("@rustic/bridge.js"));

        assert_eq!(
            get(format!("/film/{id}/.env")).await.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            get("/film/not-a-session/index.html".to_string())
                .await
                .status(),
            StatusCode::NOT_FOUND
        );

        // The same caller is turned away from the API even with a valid token.
        let api = app
            .clone()
            .oneshot(
                req("POST", "/api/list_projects")
                    .header("host", "rustic.test")
                    .header("origin", "null")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(api.status(), StatusCode::FORBIDDEN);

        let closed = api_call(&app, &token, "film_close", serde_json::json!({ "id": id })).await;
        assert_eq!(closed.status(), StatusCode::OK);
        assert_eq!(
            get(format!("/film/{id}/index.html")).await.status(),
            StatusCode::NOT_FOUND
        );
        let _ = std::fs::remove_dir_all(&dir);
    });
}
