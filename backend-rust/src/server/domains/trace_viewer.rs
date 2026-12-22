//! The Playwright Trace Viewer, built into the binary.
//!
//! The files in `trace_viewer/files/` are those of `playwright-core` 1.58.2
//! (Apache-2.0), see `trace_viewer/LICENSES.txt`. They are public, as in Bun.
//!
//! The viewer rebuilds web pages from a trace in the origin of this server, and
//! a trace is a file that a test run has uploaded. The upstream service worker
//! lets such a page run any script. So the server changes `sw.bundle.js` when it
//! serves it ([`PATCHES`]) and gives every file a content security policy.
//!
//! Bun has the viewer at [`OLD`], and its worker stays in every browser that has
//! opened a trace there. It would go on answering for that address. So the viewer
//! has another one here, and the old address leads to it and removes the worker.

use crate::server::{error::HttpError, routes::Routes, state::ServerState};
use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::digest;
use std::sync::LazyLock;

const INDEX: &str = "/trace-viewer";
const OLD: &str = "/playwright-trace-viewer";
const WORKER_NAME: &str = "sw.bundle.js";

macro_rules! files {
    ($($name:literal),*) => {
        &[$(($name, include_bytes!(concat!("trace_viewer/files/", $name)))),*]
    };
}

const FILES: &[(&str, &[u8])] = files!(
    "codeMirrorModule.DYBRYzYX.css",
    "codicon.DCmgc-ay.ttf",
    "defaultSettingsView.7ch9cixO.css",
    "index.BDwrLSGN.js",
    "index.BVu7tZDe.css",
    "index.html",
    "manifest.webmanifest",
    "playwright-logo.svg",
    "snapshot.html",
    "sw.bundle.js",
    "uiMode.Btcz36p_.css",
    "uiMode.CQJ9SCIQ.js",
    "uiMode.html",
    "xtermModule.DYP7pi_n.css"
);

const ASSETS: &[(&str, &[u8])] = files!(
    "assets/codeMirrorModule-a5XoALAZ.js",
    "assets/defaultSettingsView-CJSZINFr.js",
    "assets/xtermModule-CsJ4vdCR.js"
);

/// The start of the served worker. A trace exists before the worker starts, so it
/// cannot know the nonce that admits the script of the viewer itself.
const WORKER_PRELUDE: &str = r#"/* Modified by Veriqorn, see LICENSES.txt. Upstream: playwright-core 1.58.2. */
const VQ_NONCE = crypto.randomUUID();
const VQ_SNAPSHOT_POLICY = "script-src 'nonce-" + VQ_NONCE + "'; object-src 'none'; form-action 'none'";
const VQ_SANDBOX = (headers) => {
  const result = new Headers(headers);
  result.set("Content-Security-Policy", "sandbox");
  return result;
};
"#;

/// Takes the place of the worker at the old address. A browser looks for a new one
/// when it opens a page there.
const REMOVER: &str = r#"self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (event) => event.waitUntil((async () => {
  await self.registration.unregister();
  for (const page of await self.clients.matchAll({ type: "window" }))
    await page.navigate(page.url);
})()));
"#;

/// Each text occurs exactly once in the upstream worker.
const PATCHES: &[(&str, &str)] = &[
    // The script of a snapshot got names from the trace as unescaped source code.
    (
        r#"(${JSON.stringify(s)}${t.map(n=>`, "${n}"`).join("")})"#,
        r#"(${JSON.stringify(s).replace(/</g,"\\u003c")}${t.map(n=>", "+JSON.stringify(String(n)).replace(/</g,"\\u003c")).join("")})"#,
    ),
    // Only this script of a snapshot may run.
    ("`<script>${or(", r#"`<script nonce="${VQ_NONCE}">${or("#),
    // Text of the trace that comes before that script could take its nonce.
    (
        "(n.doctype?`<!DOCTYPE ${n.doctype}>`:\"\")",
        "(/^[\\w-]+$/.test(n.doctype)?`<!DOCTYPE ${n.doctype}>`:\"\")",
    ),
    // Event handlers and names that leave the markup. The policy stops the rest.
    (
        r#"y=_==="NOSCRIPT"?"X-NOSCRIPT":_,R=Object.entries(d||{});"#,
        r#"y=_==="NOSCRIPT"||!/^[A-Za-z][\w:.-]*$/.test(_)?"X-NOSCRIPT":_,R=Object.entries(d||{}).filter(([k])=>/^[^\s"'<>\/=]+$/.test(k)&&!/^on/i.test(k));"#,
    ),
    (
        r#"new Response(r.html,{status:200,headers:{"Content-Type":"text/html; charset=utf-8"}})"#,
        r#"new Response(r.html,{status:200,headers:{"Content-Type":"text/html; charset=utf-8","Content-Security-Policy":VQ_SNAPSHOT_POLICY}})"#,
    ),
    // Firefox over HTTPS replaced the policy of a snapshot.
    (
        r#"_.headers.set("Content-Security-Policy","upgrade-insecure-requests")"#,
        r#"_.headers.append("Content-Security-Policy","upgrade-insecure-requests")"#,
    ),
    // Everything else that comes from a trace is data: no script, no origin.
    (
        r#"d.set("Content-Length",String(o.size)),"#,
        r#"d.set("Content-Length",String(o.size)),d.set("Content-Security-Policy","sandbox"),"#,
    ),
    (
        "new Response(await this._resourceLoader(i))",
        r#"new Response(await this._resourceLoader(i),{headers:{"Content-Security-Policy":"sandbox"}})"#,
    ),
    (
        "new Response(l,{status:200,headers:xo(e.searchParams)})",
        "new Response(l,{status:200,headers:VQ_SANDBOX(xo(e.searchParams))})",
    ),
];

static WORKER: LazyLock<String> = LazyLock::new(|| {
    let upstream = std::str::from_utf8(file(FILES, WORKER_NAME).expect("a listed file"))
        .expect("the worker is UTF-8");
    PATCHES.iter().fold(
        format!("{WORKER_PRELUDE}{upstream}"),
        |worker, (from, to)| {
            assert_eq!(
                worker.matches(from).count(),
                1,
                "upstream has changed: {from}"
            );
            worker.replacen(from, to, 1)
        },
    )
});

/// The hashes that admit the inline scripts of the upstream pages.
static INLINE_SCRIPTS: LazyLock<String> = LazyLock::new(|| {
    ["index.html", "snapshot.html"]
        .map(|name| {
            let page = std::str::from_utf8(file(FILES, name).expect("a listed file"))
                .expect("the page is UTF-8");
            let script = page
                .split_once("<script>")
                .and_then(|(_, rest)| rest.split_once("</script>"))
                .expect("the page has a script")
                .0;
            let hash = digest::digest(&digest::SHA256, script.as_bytes());
            format!("'sha256-{}'", STANDARD.encode(hash))
        })
        .join(" ")
});

pub fn routes() -> Routes {
    Routes::default()
        .get(INDEX, async |uri: Uri| moved("index.html", &uri))
        .get("/trace-viewer/{file}", root_file)
        .get("/trace-viewer/assets/{file}", asset)
        .get(OLD, async |uri: Uri| moved("index.html", &uri))
        .get("/playwright-trace-viewer/{file}", old_root_file)
        .get("/playwright-trace-viewer/assets/{file}", old_asset)
}

/// Leads to a file of the viewer. Its files have relative addresses, which work
/// only below the directory, so the directory itself does not answer with a page.
fn moved(name: &str, uri: &Uri) -> Response {
    let query = uri
        .query()
        .map_or(String::new(), |query| format!("?{query}"));
    match HeaderValue::try_from(format!("{INDEX}/{name}{query}")) {
        Ok(location) => (StatusCode::FOUND, [(header::LOCATION, location)]).into_response(),
        Err(_) => not_found().into_response(),
    }
}

async fn old_root_file(
    State(state): State<ServerState>,
    Path(name): Path<String>,
    uri: Uri,
) -> Response {
    match file(FILES, &name) {
        Some(_) if name == WORKER_NAME => serve(&state, &name, Some(REMOVER.as_bytes())),
        Some(_) => moved(&name, &uri),
        None => not_found().into_response(),
    }
}

async fn old_asset(Path(name): Path<String>, uri: Uri) -> Response {
    let name = format!("assets/{name}");
    match file(ASSETS, &name) {
        Some(_) => moved(&name, &uri),
        None => not_found().into_response(),
    }
}

async fn root_file(State(state): State<ServerState>, Path(name): Path<String>) -> Response {
    let content = match name.as_str() {
        WORKER_NAME => Some(WORKER.as_bytes()),
        _ => file(FILES, &name),
    };
    serve(&state, &name, content)
}

async fn asset(State(state): State<ServerState>, Path(name): Path<String>) -> Response {
    let name = format!("assets/{name}");
    serve(&state, &name, file(ASSETS, &name))
}

fn file(files: &'static [(&str, &[u8])], name: &str) -> Option<&'static [u8]> {
    files
        .iter()
        .find(|(known, _)| *known == name)
        .map(|(_, content)| *content)
}

fn not_found() -> HttpError {
    HttpError::not_found("ASSET_NOT_FOUND", "Asset not found")
}

fn serve(state: &ServerState, name: &str, content: Option<&'static [u8]>) -> Response {
    let Some(content) = content else {
        return not_found().into_response();
    };
    let (content_type, caching) = match name.rsplit_once('.').map_or("", |(_, end)| end) {
        "html" => ("text/html; charset=utf-8", "no-cache"),
        "js" => (
            "text/javascript; charset=utf-8",
            "public, max-age=31536000, immutable",
        ),
        "css" => (
            "text/css; charset=utf-8",
            "public, max-age=31536000, immutable",
        ),
        "svg" => ("image/svg+xml", "no-cache"),
        "ttf" => ("font/ttf", "public, max-age=31536000, immutable"),
        "webmanifest" => ("application/manifest+json", "no-cache"),
        _ => ("application/octet-stream", "no-cache"),
    };
    // The address of the worker stays the same when its content changes.
    let (policy, caching) = if name == WORKER_NAME {
        // The worker loads the trace. It must not load one from elsewhere.
        let policy = "default-src 'none'; connect-src 'self' data: blob:";
        (policy.to_owned(), "no-cache")
    } else {
        (page_policy(&state.config.cors_origins), caching)
    };
    let mut response = Body::from(content).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(caching));
    if let Ok(policy) = HeaderValue::try_from(policy) {
        headers.insert(header::CONTENT_SECURITY_POLICY, policy);
    }
    response
}

/// The frontend may show the viewer in a frame.
fn page_policy(frontends: &[String]) -> String {
    format!(
        "default-src 'self'; script-src 'self' {}; style-src 'self' 'unsafe-inline'; \
         img-src 'self' data: blob:; font-src 'self' data:; media-src 'self' data: blob:; \
         connect-src 'self' data: blob:; frame-src 'self' data: blob:; object-src 'none'; \
         base-uri 'none'; form-action 'none'; frame-ancestors 'self' {}",
        *INLINE_SCRIPTS,
        frontends.join(" ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{app, config::Config, db};
    use axum::{body::to_bytes, http::Request};
    use tower::ServiceExt;

    /// No database is needed: these routes do not read one.
    async fn get(path: &str) -> Response {
        let config = Config::from_lookup(|name| match name {
            "DATABASE_URL" => Some("postgresql://nobody@127.0.0.1:1/none".into()),
            "JWT_SECRET" => Some("synthetic".into()),
            "NODE_ENV" => Some("test".into()),
            _ => None,
        })
        .unwrap();
        let pool = db::create_pool(&config.database).unwrap();
        app(routes(), ServerState::new(config, pool))
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn text(response: Response) -> String {
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        String::from_utf8_lossy(&body).into_owned()
    }

    fn header_of(response: &Response, name: header::HeaderName) -> &str {
        response.headers()[name].to_str().unwrap()
    }

    #[test]
    fn every_patch_of_the_worker_applies() {
        assert!(WORKER.starts_with("/* Modified by Veriqorn"));
        for (from, to) in PATCHES {
            assert!(WORKER.contains(to), "{from}");
        }
        assert!(!WORKER.contains("<script>${"));
        assert!(!WORKER.contains(r#"`, "${n}"`"#));
    }

    #[tokio::test]
    async fn the_viewer_is_served_with_a_policy() {
        let response = get("/trace-viewer/index.html?trace=x").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            header_of(&response, header::CONTENT_TYPE),
            "text/html; charset=utf-8"
        );
        let policy = header_of(&response, header::CONTENT_SECURITY_POLICY);
        assert!(policy.contains("script-src 'self' 'sha256-"), "{policy}");
        assert!(policy.ends_with("frame-ancestors 'self' http://localhost:3000"));
        assert!(!policy.contains("script-src 'self' 'unsafe"));
        assert!(text(response).await.contains("Playwright Trace Viewer"));

        for (name, _) in FILES.iter().chain(ASSETS) {
            let response = get(&format!("{INDEX}/{name}")).await;
            assert_eq!(response.status(), StatusCode::OK, "{name}");
        }

        let worker = get("/trace-viewer/sw.bundle.js").await;
        assert_eq!(header_of(&worker, header::CACHE_CONTROL), "no-cache");
        assert_eq!(
            header_of(&worker, header::CONTENT_SECURITY_POLICY),
            "default-src 'none'; connect-src 'self' data: blob:"
        );
        assert!(text(worker).await.contains("VQ_SNAPSHOT_POLICY"));
    }

    #[tokio::test]
    async fn the_directory_leads_to_the_page() {
        for path in [INDEX, "/trace-viewer/?trace=a%2Fb"] {
            let response = get(path).await;
            assert_eq!(response.status(), StatusCode::FOUND, "{path}");
            let query = path.split_once('?').map_or("", |(_, query)| query);
            let location = header_of(&response, header::LOCATION);
            assert!(location.starts_with("/trace-viewer/index.html"));
            assert!(location.ends_with(query));
        }
    }

    /// Browsers keep the worker that Bun has served at the old address.
    #[tokio::test]
    async fn the_old_address_leads_away_and_removes_its_worker() {
        for (path, target) in [
            ("/playwright-trace-viewer", "/trace-viewer/index.html"),
            (
                "/playwright-trace-viewer/?trace=a%2Fb",
                "/trace-viewer/index.html?trace=a%2Fb",
            ),
            (
                "/playwright-trace-viewer/index.html?trace=a%2Fb",
                "/trace-viewer/index.html?trace=a%2Fb",
            ),
            (
                "/playwright-trace-viewer/snapshot.html",
                "/trace-viewer/snapshot.html",
            ),
            (
                "/playwright-trace-viewer/assets/xtermModule-CsJ4vdCR.js",
                "/trace-viewer/assets/xtermModule-CsJ4vdCR.js",
            ),
        ] {
            let response = get(path).await;
            assert_eq!(response.status(), StatusCode::FOUND, "{path}");
            assert_eq!(header_of(&response, header::LOCATION), target);
        }
        let worker = get("/playwright-trace-viewer/sw.bundle.js").await;
        assert_eq!(worker.status(), StatusCode::OK);
        assert_eq!(header_of(&worker, header::CACHE_CONTROL), "no-cache");
        let worker = text(worker).await;
        assert!(worker.contains("unregister") && !worker.contains("fetch"));
        let missing = get("/playwright-trace-viewer/missing.js").await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn only_the_listed_files_exist() {
        for path in [
            "/trace-viewer/missing.js",
            "/trace-viewer/LICENSES.txt",
            "/trace-viewer/.gitattributes",
            "/trace-viewer/..%2Ftrace_viewer.rs",
            "/trace-viewer/assets/..%2Findex.html",
            "/trace-viewer/assets%2FxtermModule-CsJ4vdCR.js",
        ] {
            let response = get(path).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            assert!(text(response).await.contains("ASSET_NOT_FOUND"), "{path}");
        }
    }
}
