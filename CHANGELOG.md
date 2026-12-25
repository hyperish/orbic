# Changelog

All notable changes to orbic are recorded in this file. The format follows
[Keep a Changelog 1.1.0](https://keepachangelog.com/en/1.1.0/), newest first.
Dates are the crates.io publication dates (UTC).

The Hyperish family (hyve, orbic and serge) is a 0.x preview. Releases so far
have shipped breaking changes in patch versions, so a patch bump does not mean
a compatible upgrade. hyve, orbic and serge are released together at the same
version and pin each other exactly (for example `=0.1.4`), so upgrade all three
together. Entries that break existing users start with **Breaking:**.

## [Unreleased]

### Added

- PostgreSQL over TLS. sqlx is now built with rustls and the system's trusted
  roots. `sslmode=prefer` (the default) uses TLS when the server offers it,
  and `require`, `verify-ca` and `verify-full` work. Unlike libpq, `require`
  does not check the certificate, and `sslrootcert` adds to the system roots
  instead of replacing them, so use `verify-full`. Every orbic server now
  compiles rustls.
  ([#21](https://github.com/hyperish/orbic/pull/21))
- `HttpConfig::header_read_timeout` (default 75 s, also the idle timeout of a
  kept-alive connection), `body_read_timeout` (60 s, then `400`),
  `request_timeout` (30 s, then `503` with code `timeout`) and
  `max_connections` (1024). The timeouts take `None` to turn them off.
  ([#21](https://github.com/hyperish/orbic/pull/21))
- `orbic::shutdown_signal()` completes on SIGINT or SIGTERM (Ctrl-C on
  Windows), so `serve` drains under `docker stop`, Kubernetes and systemd as
  it does on Ctrl-C.
  ([#21](https://github.com/hyperish/orbic/pull/21))

- Pool settings: `Db::connect_with(url, PoolConfig)`, and for
  `Db::from_config` the `[orbic]` keys `database_max_connections` (10),
  `database_min_connections` (0), `database_acquire_timeout` (`"5s"`),
  `database_idle_timeout` (`"10m"`) and `database_max_lifetime` (`"30m"`), or
  `HYPERISH_ORBIC_DATABASE_MAX_CONNECTIONS` and so on. The last two take
  `"off"`. Values that cannot work are an error before connecting.
- `GET /health/ready` says whether the server can work now: `200 ok`, or `503`
  with `database unavailable` when a database the app provides does not answer
  within 800 ms (`HttpConfig::ready_timeout`), or `shutting down`. Use it as
  the readiness probe and `/health`, which is unchanged and ignores the
  database, as the liveness probe, so an outage does not restart every
  replica. The database is asked at most once a second. `Db::ping` does the
  asking.
- Every HTTP request has one span with its route, status and duration when the
  app provides a `hyve::trace::Tracer` at its root, also when no handler ran
  (`404`, `405`, `413`, `503 timeout`) or the client left. The outcome is a
  `http.server.request.duration` record before the span closes. Pages now
  continue the caller's `traceparent`, as API requests did.
- Feature `otlp` (off by default): `orbic::serve` sends those spans to an
  OpenTelemetry collector over OTLP/HTTP when `OTEL_EXPORTER_OTLP_ENDPOINT` is
  set. It reads the other standard `OTEL_*` variables too. It sends
  every trace the caller did not leave out (`parentbased_always_on`), and
  refuses to start when `OTEL_TRACES_SAMPLER` asks for fewer or for others. Without the feature nothing is compiled in, and without the
  variable nothing runs.
- `DbSessions` keeps sessions in the app's PostgreSQL or SQLite, so they
  outlive a restart and are shared by the servers on one database:
  `Cache::in_memory().with_sessions(DbSessions::new(&db).await?)`. It creates
  the table `orbic_sessions` when it is missing. The default is still the
  process. Idempotency keys and `RateLimit` stay in the process or Redis.
  Sign in after a `db.tx` has ended, not inside it.
  Tests of such an app sign in with `TestClient::as_user_async`.

### Changed

- **Breaking:** A query or transaction waits 5 s for a free connection, not
  30 s, and then fails with the same retryable `service_unavailable` as
  before. 30 s was also the request timeout, so an exhausted pool answered
  `503 timeout`, which a client must not retry. Set
  `database_acquire_timeout = "30s"` for the old wait. Connecting at startup
  still waits 30 s for a database that is coming up. `OrbicConfig` has five
  new public fields, so a struct literal needs `..OrbicConfig::default()`.
- **Breaking:** A stored session remembers the shape of the app's
  `SessionUser`, and one written for another shape is `401`, not misread or a
  `500`. Sessions that 0.1.5 left in Redis therefore end with this upgrade:
  users sign in once more.
- **Breaking:** With a `Tracer` at the app's root, an HTTP request's span is
  named `GET /v1/projects/{id}`, not `/v1/projects/{id}`, and has one more
  record. `RequestMeta` has a new public field, `span`, so a struct literal
  needs `..RequestMeta::default()`, and `Pipeline::adapter_request` takes the
  caller's trace.
- **Breaking:** `/health/ready` is answered by the HTTP adapter, so an app with
  a route there fails to build, as for `/health` and `/metrics`.
- **Breaking:** HTTP requests have time limits by default: a request that
  takes over 30 s is cancelled and answered `503 timeout`, a body that takes
  over 60 s is answered `400`, a request head not read in 75 s closes the
  connection, and at 1024 open connections new ones wait. Before, only
  hyper's header timeout was set, and it never fired because hyper had no
  timer.
  ([#21](https://github.com/hyperish/orbic/pull/21))
- **Breaking:** `Migrations::from_dir` fails when the directory is missing;
  it returned no migrations before. `Db::in_memory()`, `TempPostgres` and
  `hyve-orbic` still work without one.
  ([#21](https://github.com/hyperish/orbic/pull/21))
- Each pending migration runs under a lock (`pg_advisory_xact_lock` in a
  `READ COMMITTED` transaction on PostgreSQL, `BEGIN IMMEDIATE` on SQLite),
  so replicas that start together apply it once. A server whose database is
  up to date takes no lock.
  ([#21](https://github.com/hyperish/orbic/pull/21))
- `orbic-msa`'s service client drops idle connections after 60 s, before a
  server's 75 s idle timeout closes them.
  ([#21](https://github.com/hyperish/orbic/pull/21))

- **Breaking:** The first SQLite `Db` a process opens (`Db::connect` with a
  `sqlite:` URL, `Db::in_memory`, `Db::empty_in_memory`) turns off SQLite's
  memory statistics (`SQLITE_CONFIG_MEMSTATUS`) for the whole process,
  including the app's own SQLite connections (`rusqlite`, plain sqlx). After
  that, `sqlite3_memory_used`, `sqlite3_status64` and the `soft_heap_limit` /
  `hard_heap_limit` pragmas no longer work. With the statistics on, every SQLite
  allocation took one global lock, and concurrent reads queued on it. If
  something else in the process started SQLite first, SQLite refuses the
  setting and keeps its default, without a message.
  ([#14](https://github.com/hyperish/orbic/pull/14))
- `orbic-db` depends directly on `libsqlite3-sys`, with the range sqlx-sqlite
  0.9.1 already requires (`>=0.30.1, <0.41.0`), and contains orbic's first
  `unsafe` code: the single FFI call that makes the setting above.
  ([#14](https://github.com/hyperish/orbic/pull/14))

### Fixed

- A handler, guard or page that panics answers `500 internal_error` with the
  request's ID, and the connection stays open. Before, the client got a closed
  connection with no answer. The panic is logged to standard error with the
  request ID, and its message never reaches the client. `TestClient` and
  in-process calls now get the same `500` instead of the panic itself, so a
  test that expected a handler's panic to reach it must check the status. A
  server built with `panic = "abort"` still exits.
- `Db::connect("sqlite::memory:")` keeps its data. The pool closed its last
  connection after 10 idle minutes, or 30 minutes in all, and the database
  went with it.
- Errors a page hides from the client are logged like the API's, and their
  envelope carries the `requestId`.

## [0.1.5] - 2026-12-24

Released together with hyve 0.1.5 and serge 0.1.5, as a hotfix on 0.1.4 from
its own branch: nothing under Unreleased is in it.

### Fixed

- A project without a `Cargo.lock` resolves orbic again. orbic 0.1.4 requires
  `serge-web-ssr` 0.1.4 for its `serge` feature, and that requires
  `serde = "=1.0.229"`, which crates.io has yanked. orbic now requires
  `serge-web-ssr` 0.1.5.

## [0.1.4] - 2026-12-06

Released together with hyve 0.1.4 and serge 0.1.4.

### Added

- A server declaration (`[package.metadata.orbic.server]`) takes
  `default-features`, a boolean that defaults to `true`. With `false`,
  `hyve-orbic dev` builds the server with `--no-default-features` and still
  turns on its declared `features`. hyve 0.1.4's full-stack template uses this
  so that its server no longer compiles serge.
  ([#17](https://github.com/hyperish/orbic/pull/17))
- The GitHub release carries prebuilt `hyve-orbic` archives for five targets
  (aarch64-apple-darwin, x86_64-apple-darwin, x86_64-unknown-linux-musl,
  aarch64-unknown-linux-musl, x86_64-pc-windows-msvc), with `SHA256SUMS` signed
  by the Hyperish release key (Ed25519) in `SHA256SUMS.sig`. `hyve dev` 0.1.4
  downloads these instead of compiling `orbic-cli`; if they are missing, it says
  so once and compiles. The workflow that builds them was already in the 0.1.3
  source, but 0.1.3 has no archives attached.
  ([#16](https://github.com/hyperish/orbic/pull/16),
  [#18](https://github.com/hyperish/orbic/pull/18))

### Changed

- **Breaking:** In a server declaration, a `default-features` value that is not
  a boolean is an error that names the key, and so is the `default_features`
  spelling. 0.1.3 ignored both, like any other unknown key.
  ([#17](https://github.com/hyperish/orbic/pull/17))

## [0.1.3] - 2026-12-05

Released together with hyve 0.1.3 and serge 0.1.3.

### Added

- Every published crate carries the MIT `LICENSE` file
  ([432d63f](https://github.com/hyperish/orbic/commit/432d63f)).

### Fixed

- Disk storage no longer blocks the async runtime: its temporary-file create,
  publish and remove calls run on the blocking pool. A `put_part` cancelled
  during its final rename still finishes it, so a cancelled or failed write
  leaves the previous part or the complete new one, never a partial part.
  ([#13](https://github.com/hyperish/orbic/pull/13))

### Security

- `orbic-auth` compares CSRF tokens with `subtle::ConstantTimeEq`. This is
  hardening, not a fix for a demonstrated leak, and it is best effort: neither
  Rust nor LLVM guarantees constant-time execution.
  ([#12](https://github.com/hyperish/orbic/pull/12))

## [0.1.2] - 2026-12-01

Released together with hyve 0.1.2 and serge 0.1.2. orbic's own behaviour is
unchanged since 0.1.1. With hyve 0.1.2, the first `hyve dev` installs
`orbic-cli` at the workspace's version into `hyve-tools` in Cargo's home if it
is missing; a `hyve-orbic` on `PATH` at the workspace's version is used
instead.

### Changed

- orbic depends on hyve with `default-features = false`, so building orbic does
  not build the `hyve` executable that `cargo install hyve` provides.
  ([#9](https://github.com/hyperish/orbic/pull/9))
- The rules proposed with 0.1.1 are confirmed in the docs (marked 확정). Docs
  only, no behaviour change. ([#8](https://github.com/hyperish/orbic/pull/8))

## [0.1.1] - 2026-11-30

Patch release from the post-0.1.0 review. Released together with hyve 0.1.1 and
serge 0.1.1.

### Added

- `orbic::Schedule` is re-exported (feature `jobs`).

### Changed

- **Breaking:** Rate-limit counters start over on deploy, because guard keys
  now include the component's position in assembly. During a rolling deploy,
  old and new instances count separately.
- **Breaking:** When the target directory is outside the workspace, the SQLite
  development database of `hyve-orbic dev` is
  `orbic-preview/orbic_preview_<hash>.sqlite` instead of `db.sqlite`. Earlier
  rows stay in the old file. A target directory inside the workspace keeps
  `db.sqlite`.
- SQLite pools that orbic manages queue up to 256 rows per query between
  SQLite's worker and the async consumer, up from sqlx's default of 50.
  PostgreSQL is unaffected. ([#5](https://github.com/hyperish/orbic/pull/5))

### Fixed

- `RateLimit`: sibling components mounted at the same prefix no longer share
  one counter.
- Schedules: several `every()` closures in one component no longer fail
  assembly as duplicates. The first keeps its name; repeats get `#2`, `#3` in
  declaration order.
- Redis `RateLimit`: a zero limit refuses with 429, and a zero window resets
  right away. Both used to fail the request with `cache_unavailable`.
- `hyve-orbic dev`: workspaces that share one `CARGO_TARGET_DIR` get separate
  SQLite development databases.
- Scheduler: a run held for reconciliation is logged.

### Security

- Only the site adapter's `Content-Security-Policy` and `Cache-Control` replace
  the default security headers. HSTS, `X-Content-Type-Options` and
  `Referrer-Policy` are always the defaults.

## [0.1.0] - 2026-11-27

First non-prerelease version. Released together with hyve 0.1.0 and serge
0.1.0. ([#2](https://github.com/hyperish/orbic/pull/2),
[#3](https://github.com/hyperish/orbic/pull/3),
[#4](https://github.com/hyperish/orbic/pull/4))

### Added

- Optional features of the `orbic` crate, most backed by their own crate:
  - `cache-redis`: shared Redis/Valkey cache, sessions, request limits and
    idempotency.
  - `storage` and `storage-s3`: streamed, verified file uploads on local disk,
    and multipart uploads to an S3-compatible bucket.
  - `jobs`: durable background work in the app's database, with schedules.
  - `realtime`: durable rooms over WebTransport and WebSocket.
  - `msa`: service discovery, traced RPC and transactional service events.
  - `notify`: email and push notifications, and signed webhooks.
  - `serge`: serving validated serge production bundles with guarded routes and
    streaming SSR.
  - `ipc`: server functions over same-user Unix sockets and Windows pipes.
- `orbic::openapi_json` returns the OpenAPI document an app serves.
- `orbic::serve` accepts any `ServerListener`; `tokio::net::TcpListener` is
  one.

### Changed

- **Breaking:** The `hyve-orbic preview` command is now `hyve-orbic dev`, and
  `hyve-orbic stages` lists `dev` instead of `preview`
  ([ffb2d27](https://github.com/hyperish/orbic/commit/ffb2d27)).

## [0.1.0-alpha.1] - 2026-11-25

This entry covers the prereleases 0.1.0-alpha.0 and 0.1.0-alpha.1, both
published on 2026-11-25. They are the first implementation of Phase 1.

### Added

- `orbic-core`: the `BackendComponent` tree, assembly checks and the
  transport-neutral pipeline.
- `orbic-macros`: `#[table]`, `sql!` checked against an offline cache, `ttl!`,
  `key!` and `tag!`.
- `orbic-cache`: in-memory cache and stores, the Idempotency-Key gate and
  `RateLimit`.
- `orbic-db`: PostgreSQL and SQLite access, transactions and migrations.
- `orbic-auth`: opaque sessions, CSRF, Bearer tokens, refresh rotation and
  `AuthGuard`.
- `orbic-adapter-http`: an HTTP/1.1 adapter over hyper.
- `orbic-openapi`: OpenAPI 3.1 documents built from hyve schemas, served as
  JSON.
- `orbic`: the facade, with `TestClient`, an in-process transport and `serve`.
  It re-exports `Migrations` (alpha.1).
- `hyve-orbic` (package `orbic-cli`): `stages`, `codegen`, which writes the
  `sql!` offline cache, and `preview`, which builds and runs the servers a
  workspace declares and restarts them when their sources change. In alpha.1,
  `preview` gives the servers a local database and keeps the `sql!` cache, and
  the command answers `--version` and `--help`.
- The `[orbic]` configuration has one schema, `orbic_db::OrbicConfig`, with
  `database_url`; the loader refuses unknown keys (alpha.1).

### Changed

- The licence is MIT only. 0.0.1-alpha.0 was published as MIT OR Apache-2.0.

## [0.0.1-alpha.0] - 2026-11-19

### Added

- Initial scaffold of the `orbic` crate: `BackendComponent`, `OrbicApp`,
  `RouteSpec` and `HttpMethod` types for declaring routes, with no server.
  Licensed MIT OR Apache-2.0.

[Unreleased]: https://github.com/hyperish/orbic/compare/v0.1.5...HEAD
[0.1.5]: https://github.com/hyperish/orbic/compare/v0.1.4...v0.1.5
[0.1.4]: https://github.com/hyperish/orbic/compare/v0.1.3...v0.1.4
[0.1.3]: https://github.com/hyperish/orbic/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/hyperish/orbic/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/hyperish/orbic/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/hyperish/orbic/compare/v0.1.0-alpha.1...v0.1.0
[0.1.0-alpha.1]: https://github.com/hyperish/orbic/compare/v0.0.1-alpha.0...v0.1.0-alpha.1
[0.0.1-alpha.0]: https://github.com/hyperish/orbic/tree/v0.0.1-alpha.0
