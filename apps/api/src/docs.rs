//! The API contract as a browsable page, for testing (owner, 18 Dec 2026).
//! Mounted only when `SCANPAY_ENV` is `local` or `dev` (config).

use axum::{
    Router,
    http::header,
    response::{Html, IntoResponse},
    routing::get,
};

/// `docs/api/openapi.yaml`, compiled in, so the page always matches the
/// build.
const SPEC: &str = include_str!("../../../docs/api/openapi.yaml");

/// Swagger UI from the jsDelivr CDN (major version 5), reading the spec
/// from this API, so "Try it out" calls the running API.
const PAGE: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Scanpay API</title>
<link rel="stylesheet" href="https://cdn.jsdelivr.net/npm/swagger-ui-dist@5/swagger-ui.css">
</head>
<body>
<div id="swagger-ui"></div>
<script src="https://cdn.jsdelivr.net/npm/swagger-ui-dist@5/swagger-ui-bundle.js"></script>
<script>
SwaggerUIBundle({
  url: "/docs/openapi.yaml",
  dom_id: "#swagger-ui",
  persistAuthorization: true,
});
</script>
</body>
</html>
"##;

pub fn routes() -> Router {
    Router::new()
        .route("/docs", get(page))
        .route("/docs/openapi.yaml", get(spec))
}

async fn page() -> Html<&'static str> {
    Html(PAGE)
}

async fn spec() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "application/yaml")], SPEC)
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;

    async fn get_text(uri: &str) -> (StatusCode, String, String) {
        let response = routes()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let content_type = response.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .to_owned();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            content_type,
            String::from_utf8(body.to_vec()).unwrap(),
        )
    }

    #[tokio::test]
    async fn the_page_is_swagger_ui_reading_this_apis_spec() {
        let (status, content_type, body) = get_text("/docs").await;
        assert_eq!(status, StatusCode::OK);
        assert!(content_type.starts_with("text/html"));
        assert!(body.contains("swagger-ui-dist@5"));
        assert!(body.contains("url: \"/docs/openapi.yaml\""));
    }

    #[tokio::test]
    async fn the_spec_is_the_documented_file() {
        let (status, content_type, body) = get_text("/docs/openapi.yaml").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type, "application/yaml");
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let file = std::fs::read_to_string(root.join("../../docs/api/openapi.yaml")).unwrap();
        assert_eq!(body, file);
    }
}
