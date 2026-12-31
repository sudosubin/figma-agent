//! Validate browser origins before serving fonts or answering CORS preflights.

use crate::config::Config;
use crate::routes;
use anyhow::Result;
use axum::{
    body::Body,
    extract::Request,
    http::{HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Router, ServiceExt,
};
use regex_automata::dfa::regex::Regex;
use std::sync::{Arc, LazyLock};
use tower::Layer;
use tower_http::normalize_path::NormalizePathLayer;

// Figma Agent 126.13.7 uses the loopback pattern for both schemes.
static LOOPBACK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(localhost|127\.0\.0\.1)(?::[0-9]+)?$").unwrap());
static HTTPS_HOSTS: LazyLock<[Regex; 6]> = LazyLock::new(|| {
    [
        r"^(www\.|admin\.)?figma\.com$",
        r"^(admin\.)?staging\.figma\.com$",
        r"^(admin\.)?(?:[a-zA-Z0-9_]+\.)?figma\.engineering(?::[0-9]+)?$",
        r"^(www\.|admin\.)?figma-gov\.com$",
        r"^(admin\.)?apple\.figma\.com$",
        r"^[a-zA-Z0-9_-]+\.figdev\.systems$",
    ]
    .map(|pattern| Regex::new(pattern).unwrap())
});

fn allowed_origin(origin: &str) -> bool {
    let Some((scheme @ ("http" | "https"), authority)) = origin.split_once("://") else {
        return false;
    };
    // Match the entire serialized authority so paths and credentials cannot be ignored.
    if let Some((_, port)) = authority.split_once(':') {
        if port.parse::<u16>().is_err() {
            return false;
        }
    }
    LOOPBACK.is_match(authority)
        || (scheme == "https" && HTTPS_HOSTS.iter().any(|re| re.is_match(authority)))
}

pub async fn serve(config: Config) -> Result<()> {
    let http_addr = format!("{}:{}", config.host, config.port);
    #[cfg(feature = "tls")]
    let tls_addr = config.tls_port.map(|p| format!("{}:{}", config.host, p));
    let state = Arc::new(config);

    let router = Router::new()
        .route("/figma/version", get(routes::version))
        .route("/figma/font-files", get(routes::font_files))
        .route("/figma/font-file", get(routes::font_file))
        .with_state(state.clone())
        .layer(middleware::from_fn(cors_middleware));

    // Must wrap Router from outside, rewrites path before route matching.
    let app = NormalizePathLayer::trim_trailing_slash().layer(router);

    let http_listener = tokio::net::TcpListener::bind(&http_addr).await?;
    tracing::info!(addr = %http_addr, "listening (http)");

    let http_task = tokio::spawn({
        let app = app.clone();
        async move {
            let svc = ServiceExt::<axum::extract::Request>::into_make_service(app);
            axum::serve(http_listener, svc).await
        }
    });

    #[cfg(feature = "tls")]
    let tls_task = tls_addr.map(|addr| tokio::spawn(spawn_tls(addr, app.clone(), state.clone())));

    http_task.await??;
    #[cfg(feature = "tls")]
    if let Some(t) = tls_task {
        t.await??;
    }
    Ok(())
}

async fn cors_middleware(req: Request, next: Next) -> Response {
    let mut origins = req.headers().get_all("origin").iter();
    let Some(origin) = origins.next() else {
        return StatusCode::FORBIDDEN.into_response();
    };
    if origins.next().is_some() || !origin.to_str().is_ok_and(allowed_origin) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let origin = origin.clone();
    let is_options = req.method() == Method::OPTIONS;
    let mut resp = if is_options {
        let mut r = Response::new(Body::empty());
        *r.status_mut() = StatusCode::NO_CONTENT;
        r
    } else {
        next.run(req).await
    };
    let h = resp.headers_mut();
    // axum's auto-OPTIONS handler can sneak an `allow` in; strip for parity.
    h.remove("allow");
    h.insert("access-control-allow-origin", origin);
    h.insert("vary", HeaderValue::from_static("Origin"));
    if is_options {
        h.insert(
            "access-control-allow-headers",
            HeaderValue::from_static("Content-Type, Accept"),
        );
        h.insert("access-control-max-age", HeaderValue::from_static("600"));
        h.insert(
            "access-control-allow-private-network",
            HeaderValue::from_static("true"),
        );
        h.insert(
            "access-control-allow-methods",
            HeaderValue::from_static("POST, GET, OPTIONS"),
        );
    }
    resp
}

#[cfg(feature = "tls")]
async fn spawn_tls(
    addr: String,
    app: tower_http::normalize_path::NormalizePath<Router>,
    state: Arc<Config>,
) -> anyhow::Result<()> {
    use std::net::SocketAddr;
    let cfg = crate::tls::build_config(state.tls_cert.as_deref(), state.tls_key.as_deref()).await?;
    let socket: SocketAddr = addr.parse()?;
    tracing::info!(%addr, "listening (https)");
    let svc = ServiceExt::<axum::extract::Request>::into_make_service(app);
    axum_server::bind_rustls(socket, cfg).serve(svc).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::Service;

    #[test]
    fn upstream_origin_patterns() {
        assert!(allowed_origin("https://www.figma.com"));
        assert!(allowed_origin("https://dev.figma.engineering:8080"));
        assert!(allowed_origin("http://localhost:3000"));

        assert!(!allowed_origin("http://www.figma.com"));
        assert!(!allowed_origin("https://www.figma.com.example.org"));
        assert!(!allowed_origin("http://localhost:65536"));
    }

    async fn request(method: Method, origins: &[&str]) -> Response {
        let mut app = Router::new()
            .route("/figma/version", get(routes::version))
            .layer(middleware::from_fn(cors_middleware));
        let mut req = Request::builder().method(method).uri("/figma/version");
        for origin in origins {
            req = req.header("origin", *origin);
        }
        app.call(req.body(Body::empty()).unwrap()).await.unwrap()
    }

    #[tokio::test]
    async fn cors_only_echoes_one_validated_origin() {
        let origin = "https://apple.figma.com";
        for method in [Method::GET, Method::OPTIONS] {
            let resp = request(method.clone(), &[origin]).await;
            assert_eq!(resp.headers()["access-control-allow-origin"], origin);
            assert_eq!(resp.headers()["vary"], "Origin");
            if method == Method::OPTIONS {
                assert_eq!(resp.status(), StatusCode::NO_CONTENT);
                assert_eq!(
                    resp.headers()["access-control-allow-private-network"],
                    "true"
                );
            } else {
                assert_eq!(resp.status(), StatusCode::OK);
            }
            for origins in [&[][..], &["https://example.org"], &[origin, origin]] {
                let resp = request(method.clone(), origins).await;
                assert_eq!(resp.status(), StatusCode::FORBIDDEN);
                assert!(!resp.headers().contains_key("access-control-allow-origin"));
            }
        }
    }
}
