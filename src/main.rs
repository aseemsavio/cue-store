#![deny(clippy::unwrap_used, clippy::expect_used)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod api;
mod auth;
mod cleanup;
mod config;
mod cursor;
mod db;
mod documents;
mod embed;
mod entity;
mod error;
mod graph;
mod idempotency;
mod ids;
mod imports;
mod jobs;
mod jwt;
mod mcp;
mod memories;
mod metrics;
mod models;
mod normalize;
mod oauth;
mod observability;
mod outbox;
mod query;
mod relations;
mod spaces;
mod vectors;
mod webauth;

use axum::http::{header, HeaderValue};
use axum::middleware::{self, Next};
use axum::routing::{delete, get, post};
use axum::Router;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tower_http::compression::CompressionLayer;
use tower_http::trace::TraceLayer;

use auth::AppState;
use config::Config;

async fn security_headers_middleware(
    req: axum::extract::Request,
    next: Next,
) -> axum::response::Response {
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    let pairs: [(&'static str, &'static str); 5] = [
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "no-referrer"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=()",
        ),
        ("cross-origin-opener-policy", "same-origin"),
    ];
    for (k, v) in pairs {
        headers.insert(
            header::HeaderName::from_static(k),
            HeaderValue::from_static(v),
        );
    }
    resp
}

fn build_router(state: Arc<AppState>) -> Router {
    let v1 = Router::new()
        .route("/whoami", get(api::whoami))
        .route("/stats", get(api::stats_handler))
        .route(
            "/spaces",
            get(api::list_spaces_handler).post(api::create_space_handler),
        )
        .route(
            "/spaces/{id}",
            get(api::get_space_handler)
                .patch(api::update_space_handler)
                .delete(api::delete_space_handler),
        )
        .route("/admin/users", get(api::admin_users))
        .route(
            "/api-keys",
            get(api::list_api_keys).post(api::create_api_key),
        )
        .route("/api-keys/{id}", delete(api::delete_api_key))
        .route(
            "/memories",
            get(api::list_memories_handler).post(api::create_memory),
        )
        .route(
            "/memories/{id}",
            get(api::get_memory_handler).delete(api::delete_memory_handler),
        )
        .route("/memories/batch", post(api::create_memories_batch_handler))
        .route(
            "/memories/batch-delete",
            post(api::delete_memories_batch_handler),
        )
        .route("/query", post(api::query_handler))
        .route("/documents", get(api::list_documents_handler))
        .route("/documents", post(api::create_document_handler))
        .route(
            "/documents/batch",
            post(api::create_documents_batch_handler),
        )
        .route(
            "/documents/batch-delete",
            post(api::delete_documents_batch_handler),
        )
        .route(
            "/documents/{doc_id}",
            get(api::get_document_handler).delete(api::delete_document_handler),
        )
        .route(
            "/documents/{doc_id}/versions",
            post(api::add_document_version_handler),
        )
        .route(
            "/documents/{doc_id}/versions/batch",
            post(api::add_document_versions_batch_handler),
        )
        .route("/imports", post(api::create_import_handler))
        .route("/imports/{id}", get(api::get_import_handler))
        .route(
            "/graph/relations",
            get(api::list_relations_handler).post(api::create_relation_handler),
        )
        .route(
            "/graph/relations/batch",
            post(api::create_relations_batch_handler),
        )
        .route(
            "/graph/relations/batch-delete",
            post(api::batch_delete_relations_handler),
        )
        .route(
            "/graph/relations/{id}",
            delete(api::delete_relation_handler),
        )
        .route("/graph/entities", get(api::list_entities_handler))
        .route("/graph/entities/{id}", get(api::get_entity_handler))
        .route("/graph/traverse", post(api::traverse_handler));

    let auth_routes = Router::new()
        .route("/login", get(webauth::login))
        .route("/callback", get(webauth::callback))
        .route("/refresh", post(webauth::refresh))
        .route("/logout", post(webauth::logout))
        .route("/config", get(webauth::auth_config));

    let oauth_routes = Router::new()
        .route("/register", post(oauth::register))
        .route(
            "/authorize",
            get(oauth::authorize_get).post(oauth::authorize_post),
        )
        .route("/token", post(oauth::token))
        .route("/revoke", post(oauth::revoke));

    let well_known = Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(oauth::protected_resource_metadata),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(oauth::protected_resource_metadata),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth::authorization_server_metadata),
        );

    Router::new()
        .route("/healthz", get(api::healthz))
        .route("/readyz", get(api::readyz))
        .route("/metrics", get(api::metrics))
        .route("/version", get(api::version))
        .route("/.well-known/jwks.json", get(api::jwks))
        .merge(route_well_known(well_known))
        .nest("/v1", v1)
        .nest("/auth", auth_routes)
        .nest("/oauth", oauth_routes)
        .route("/mcp", post(mcp::handle_mcp).get(mcp::mcp_info))
        .merge(route_static())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            api::obs_middleware,
        ))
        .layer(middleware::from_fn(security_headers_middleware))
        .layer(CompressionLayer::new())
        .layer(TraceLayer::new_for_http())
        .layer(axum::extract::DefaultBodyLimit::max(
            state.config.max_doc_bytes.saturating_add(1024 * 1024),
        ))
        .with_state(state)
}

fn route_well_known(r: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    r
}

fn route_static() -> Router<Arc<AppState>> {
    Router::new().fallback(api::static_handler)
}

fn healthcheck() -> i32 {
    use std::io::{Read, Write};
    let bind = std::env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:3000".to_string());
    let port: u16 = bind
        .rsplit(':')
        .next()
        .and_then(|p| p.trim_end_matches(']').parse().ok())
        .unwrap_or(3000);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = match std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
        Ok(s) => s,
        Err(_) => return 1,
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    if stream
        .write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .is_err()
    {
        return 1;
    }
    let mut buf = String::new();
    let _ = stream.read_to_string(&mut buf);
    if buf
        .lines()
        .next()
        .map(|l| l.contains(" 200 "))
        .unwrap_or(false)
    {
        0
    } else {
        1
    }
}

async fn wait_for_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return "signal";
            }
        };
        let mut int = match signal(SignalKind::interrupt()) {
            Ok(s) => s,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return "signal";
            }
        };
        tokio::select! {
            _ = term.recv() => "SIGTERM",
            _ = int.recv() => "SIGINT",
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "signal"
    }
}

async fn startup_connect(cfg: &Config) -> Result<sqlx::PgPool, String> {
    let mut last_err = String::new();
    for attempt in 1..=10u32 {
        match db::connect(cfg).await {
            Ok(pool) => match db::migrate(&pool).await {
                Ok(()) => return Ok(pool),
                Err(e) => last_err = e,
            },
            Err(e) => last_err = e,
        }
        tracing::warn!(attempt, error = %last_err, "postgres not ready; retrying");
        tokio::time::sleep(Duration::from_secs((attempt as u64).min(5))).await;
    }
    Err(last_err)
}

async fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(|s| s.as_str()) == Some("healthcheck") {
        return Err(format!("healthcheck-exit-{}", healthcheck()));
    }
    if args.first().map(|s| s.as_str()) == Some("oauth-client") {
        return match oauth::cli_oauth_client(&args[1..]).await {
            Ok(()) => Ok(()),
            Err(e) => Err(format!("oauth-client-exit-1: {e}")),
        };
    }

    let config = Config::from_env()?;
    config.validate_startup()?;
    let _otel = observability::init_tracing(&config.log_format);
    let bind = config.bind_addr.clone();
    tracing::info!(
        bind = %bind,
        public_origin = %config.public_origin,
        service = "cue-store",
        version = metrics::version(),
        "starting cue-store"
    );

    let pool = startup_connect(&config).await?;
    let jwt = jwt::JwtKeys::from_json(config.jwt_keys_json.as_deref(), !config.is_production())
        .map_err(|e| format!("jwt keys: {e}"))?;

    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(15))
        .user_agent(format!("cue-store/{}", metrics::version()))
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    let embedder: Arc<dyn embed::Embedder> = match std::env::var("EMBEDDING_MOCK")
        .map(|v| matches!(v.trim().to_lowercase().as_str(), "true" | "1" | "yes"))
        .unwrap_or(false)
    {
        true => Arc::new(embed::MockEmbedder::new(
            &config.embedding_model,
            config.embedding_dim,
        )),
        false => Arc::new(embed::TeiEmbedder::new(
            &config.embedding_base_url,
            &config.embedding_model,
            config.embedding_dim,
            http.clone(),
        )),
    };
    let embedder =
        embed::EmbedderHandle::new(embedder, config.embed_batch, config.embedding_timeout_ms);

    let state = Arc::new(AppState::new(pool, config, jwt, embedder, http));
    if state.config.disable_auth {
        auth::ensure_dev_user(&state)
            .await
            .map_err(|e| format!("dev user init: {}", e.description()))?;
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let router = build_router(state.clone());

    tokio::spawn(api::external_init_loop(state.clone(), shutdown_rx.clone()));
    tokio::spawn(jobs::cleanup_loop(state.clone(), shutdown_rx.clone()));
    tokio::spawn(jobs::purge_loop(state.clone(), shutdown_rx.clone()));
    tokio::spawn(outbox::outbox_loop(state.clone(), shutdown_rx.clone()));
    tokio::spawn(imports::import_loop(state.clone(), shutdown_rx.clone()));

    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .map_err(|e| format!("bind {bind}: {e}"))?;
    tracing::info!(bind = %bind, "listening");

    let state_for_shutdown = state.clone();
    let shutdown_tx_signal = shutdown_tx.clone();
    let server = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let sig = wait_for_signal().await;
        tracing::info!(signal = sig, "shutdown signal received; draining");
        state_for_shutdown
            .draining
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = shutdown_tx_signal.send(true);
    });

    if let Err(e) = server.await {
        tracing::error!(error = %e, "server error");
    }
    let _ = shutdown_tx.send(true);
    tracing::info!("server stopped");
    Ok(())
}

fn main() {
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("runtime: {e}"))
        .and_then(|rt| rt.block_on(run()));
    match result {
        Ok(()) => {}
        Err(e) if e.starts_with("healthcheck-exit-") => {
            let code: i32 = e
                .trim_start_matches("healthcheck-exit-")
                .parse()
                .unwrap_or(1);
            std::process::exit(code);
        }
        Err(e) if e.starts_with("oauth-client-exit-1: ") => {
            eprintln!("{}", e.trim_start_matches("oauth-client-exit-1: "));
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("[cue-store] startup error: {e}");
            std::process::exit(1);
        }
    }
}
