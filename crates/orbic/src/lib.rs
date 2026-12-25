//! `orbic` — component-based backend framework of the Hyperish family.
//!
//! ```ignore
//! use hyve::prelude::*;
//! use orbic::prelude::*;
//!
//! pub fn app(db: Db, cache: Cache) -> OrbicApp {
//!     OrbicApp::new()
//!         .provide(db)
//!         .provide(cache)
//!         .openapi("/docs")
//!         .mount("/v1", project_component())
//! }
//! ```
//!
//! - Serve it with [`serve`]; test it without a port with [`TestClient`],
//!   which goes through the same HTTP translation as the server.
//! - `#[server]` functions are called through a transport provided in the
//!   scope: [`InProcess`] runs them through the pipeline without
//!   serialization (single binaries, port-less full-stack tests);
//!   `TestClient` also offers both HTTP rails (`hyve::api::TestClient`).
//!
//! Without the `server` feature (shared crates in client builds) this crate
//! exports only the macros, so `wasm32` clients never link the runtime
//! (`docs/01-dx-and-dsl.md` §1, 공유 모델의 `#[table]`).

#[cfg(feature = "server")]
mod in_process;
#[cfg(feature = "jobs")]
mod scheduler;
#[cfg(feature = "server")]
mod testing;

pub use orbic_macros::{key, sql, table, tag, ttl};

/// The result type of handlers: `HyveResult<T>` itself, so no conversion
/// happens between layers.
pub type OrbicResult<T> = hyve::HyveResult<T>;

#[cfg(feature = "server")]
pub use crate::in_process::InProcess;
#[cfg(feature = "server")]
pub use crate::testing::{TestClient, TestRequest, TestResponse};
#[cfg(feature = "server")]
pub use orbic_adapter_http::{HttpApp, HttpConfig, HttpError, ServerListener, shutdown_signal};
#[cfg(feature = "server")]
pub use orbic_auth::{AuthConfig, AuthGuard, Client, DbSessions, SessionUser, SignedIn};
#[cfg(feature = "server")]
pub use orbic_cache::{Cache, CacheOpts};
/// Timing for [`BackendComponent::scheduled`]: a fixed interval or a UTC cron.
#[cfg(feature = "jobs")]
pub use orbic_core::Schedule;
#[cfg(feature = "server")]
pub use orbic_core::{
    AssemblyError, BackendComponent, Credential, OrbicApp, Pipeline, Principal, RateLimit,
    component,
};
#[cfg(feature = "server")]
pub use orbic_db::{Db, Migrations, OrbicConfig, PoolConfig, Tx};
#[cfg(feature = "jobs")]
pub use orbic_jobs as jobs;
#[cfg(feature = "msa")]
pub use orbic_msa as msa;
#[cfg(feature = "notify")]
pub use orbic_notify as notify;
#[cfg(feature = "server")]
pub use orbic_openapi::{OpenApiExt, OpenApiInfo};
#[cfg(feature = "otlp")]
pub use orbic_otlp::Otlp;
#[cfg(feature = "realtime")]
pub use orbic_realtime::{self as realtime, RoomExt};
#[cfg(feature = "storage")]
pub use orbic_storage as storage;

/// Why an app could not be put behind HTTP.
#[cfg(feature = "server")]
#[derive(Debug)]
pub enum BuildError {
    /// The component tree is invalid.
    Assembly(AssemblyError),
    /// The HTTP settings or reserved paths are invalid.
    Http(HttpError),
}

#[cfg(feature = "server")]
impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BuildError::Assembly(e) => e.fmt(f),
            BuildError::Http(e) => e.fmt(f),
        }
    }
}

#[cfg(feature = "server")]
impl std::error::Error for BuildError {}

/// Assembles `app` and puts it behind the HTTP adapter, with its OpenAPI
/// document when the app asked for one. `/health/ready` checks every
/// database the app provides, at its root or in a component.
#[cfg(feature = "server")]
pub fn http_app(app: OrbicApp) -> Result<HttpApp, BuildError> {
    let pipeline = app.build().map_err(BuildError::Assembly)?;
    let mut databases: Vec<Db> = Vec::new();
    for db in pipeline.provided_anywhere::<Db>() {
        if !databases.iter().any(|seen| seen.ptr_eq(&db)) {
            databases.push((*db).clone());
        }
    }
    let mut http = HttpApp::new(pipeline).map_err(BuildError::Http)?;
    for db in databases {
        http = http.ready_when("database", move || {
            let db = db.clone();
            async move { db.ping().await }
        });
    }
    orbic_openapi::attach(http).map_err(BuildError::Http)
}

/// Exports the app's OpenAPI contract for a schema baseline or `hyve lint`.
/// Assembly checks the same routes and guards as the HTTP server.
#[cfg(feature = "server")]
pub fn openapi_json(app: OrbicApp) -> Result<String, BuildError> {
    let pipeline = app.build().map_err(BuildError::Assembly)?;
    let http = HttpApp::new(pipeline).map_err(BuildError::Http)?;
    Ok(orbic_openapi::json(&http))
}

/// Serves `app` over HTTP/1.1 on `listener` until `shutdown` resolves
/// ([`HttpApp::serve`]: plain HTTP only on loopback, graceful drain). In a
/// server's `main`, pass [`shutdown_signal()`] so SIGTERM from `docker
/// stop`, Kubernetes or systemd drains it like Ctrl-C:
///
/// ```ignore
/// let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await?;
/// orbic::serve(app(db, cache), listener, orbic::shutdown_signal()).await?;
/// ```
///
/// With the `otlp` feature, request spans go to the OpenTelemetry collector
/// that `OTEL_EXPORTER_OTLP_ENDPOINT` names, unless the app provides a
/// `Tracer` itself. Without that variable the feature does nothing.
#[cfg(feature = "server")]
pub async fn serve(
    app: OrbicApp,
    listener: impl ServerListener,
    shutdown: impl std::future::Future<Output = ()>,
) -> std::io::Result<()> {
    #[cfg(feature = "otlp")]
    if !app.provides::<hyve::trace::Tracer>()
        && let Some(otlp) = Otlp::from_env().map_err(std::io::Error::other)?
    {
        let served = run(app.provide(otlp.tracer()), listener, shutdown).await;
        otlp.shutdown().await;
        return served;
    }
    run(app, listener, shutdown).await
}

#[cfg(feature = "server")]
async fn run(
    app: OrbicApp,
    listener: impl ServerListener,
    shutdown: impl std::future::Future<Output = ()>,
) -> std::io::Result<()> {
    let http = http_app(app).map_err(std::io::Error::other)?;
    #[cfg(feature = "jobs")]
    if !http.pipeline().schedules().is_empty() {
        return scheduler::serve(http, listener, shutdown).await;
    }
    http.serve(listener, shutdown).await
}

/// Same-user local RPC listeners for use with [`serve`].
#[cfg(all(feature = "ipc", any(unix, windows)))]
pub use hyve::ipc;

/// Mount a production web bundle and its route policies at the app root.
#[cfg(feature = "serge")]
pub use orbic_adapter_serge as site;

/// Everything most code needs: `use orbic::prelude::*;` (next to
/// `use hyve::prelude::*;`).
pub mod prelude {
    pub use crate::OrbicResult;
    #[cfg(feature = "server")]
    pub use crate::{
        AuthConfig, AuthGuard, BackendComponent, Cache, CacheOpts, Client, Db, OpenApiExt,
        OrbicApp, RateLimit, SessionUser, SignedIn, TestClient, Tx, component,
    };
    pub use orbic_macros::{key, sql, table, tag, ttl};
    #[cfg(feature = "realtime")]
    pub use orbic_realtime::RoomExt;
}

#[doc(hidden)]
pub mod __private {
    pub use hyve::HyveError;
    #[cfg(feature = "server")]
    pub use orbic_auth as auth;
    #[cfg(feature = "server")]
    pub use orbic_cache as cache;
    #[cfg(feature = "server")]
    pub use orbic_db as db;
}
