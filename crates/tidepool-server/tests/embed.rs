//! The UI compiled into the binary. Only meaningful with `embed-assets`, which
//! needs `frontend/dist` to exist: run with `just test-embed` after
//! `just build`. Without the feature this file compiles to nothing.
#![cfg(feature = "embed-assets")]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use tidepool_config::ConfigSet;
use tidepool_model::{Catalog, compile};
use tidepool_server::{AppState, Tokens, router, ui};
use tidepool_store::WriterConfig;
use tower::ServiceExt;

async fn get(path: &str) -> (StatusCode, Option<String>, String) {
    let (Some(empty), _) = compile(&ConfigSet::default(), &Catalog::default()) else {
        panic!("the empty project should compile");
    };
    let state = match AppState::new(
        Arc::new(empty.model),
        WriterConfig::default(),
        ui::embedded(),
        Tokens::default(),
    ) {
        Ok(state) => Arc::new(state),
        Err(err) => panic!("starting the writer: {err}"),
    };
    state.set_ready();
    let request = match Request::builder().uri(path).body(Body::empty()) {
        Ok(request) => request,
        Err(err) => panic!("building a request for {path}: {err}"),
    };
    let response = match router(state).oneshot(request).await {
        Ok(response) => response,
        Err(err) => panic!("the router is infallible: {err}"),
    };
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let body = match response.into_body().collect().await {
        Ok(collected) => String::from_utf8_lossy(&collected.to_bytes()).into_owned(),
        Err(err) => panic!("reading {path}: {err}"),
    };
    (status, content_type, body)
}

#[tokio::test]
async fn the_embedded_app_is_served_at_the_root() {
    let (status, content_type, body) = get("/").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type.as_deref(), Some("text/html; charset=utf-8"));
    assert!(
        body.contains("<title>tidepool</title>"),
        "not the app's index.html: {body}"
    );
}

#[tokio::test]
async fn everything_the_index_references_is_embedded() {
    let (_, _, index) = get("/").await;
    let referenced: Vec<&str> = index
        .split(['"', '\''])
        .filter(|s| s.starts_with("/assets/"))
        .collect();
    assert!(
        referenced.iter().any(|s| std::path::Path::new(s)
            .extension()
            .is_some_and(|e| e == "wasm")),
        "the index should reference the wasm bundle: {index}"
    );
    for path in referenced {
        let (status, _, _) = get(path).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{path} is referenced but not embedded"
        );
    }
}

#[tokio::test]
async fn the_wasm_bundle_is_embedded_compressed() {
    let Some(assets) = ui::embedded() else {
        panic!("built without the UI");
    };
    let (_, _, index) = get("/").await;
    let Some(wasm) = index
        .split(['"', '\''])
        .filter_map(|s| s.strip_prefix('/'))
        .find(|s| s.rsplit('.').next() == Some("wasm"))
    else {
        panic!("the index should reference the wasm bundle: {index}");
    };
    let size = |key: &str| {
        assets
            .get(key)
            .map_or_else(|| panic!("{key} isn't embedded"), |bytes| bytes.len())
    };
    let raw = size(wasm);
    for extension in ["br", "gz"] {
        let packed = size(&format!("{wasm}.{extension}"));
        assert!(packed * 2 < raw, "{extension}: {packed} of {raw} bytes");
    }
}
