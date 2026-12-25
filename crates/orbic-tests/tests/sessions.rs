//! Sessions in the app's database, on PostgreSQL
//! (`HYPERISH_TEST_POSTGRES_URL`) and a SQLite file
//! (`docs/03-adapters-and-pipeline.md` §2, DB 세션 저장소). Each "server"
//! here has a pool of its own, as separate processes have.
#![cfg(feature = "server")]

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use hyve::api::Method;
use hyve::prelude::*;
use orbic::__private::auth;
use orbic::__private::db::{Migrations, PoolConfig, Sql, bind, projection, testing::TempPostgres};
use orbic::{
    AuthConfig, AuthGuard, Cache, Client, Db, DbSessions, OrbicApp, SessionUser, SignedIn,
    TestClient, component,
};

#[model]
#[derive(Debug, Clone)]
struct Member {
    name: String,
}
impl SessionUser for Member {
    fn principal(&self) -> String {
        self.name.clone()
    }
}

#[model]
#[derive(Debug, Clone)]
struct Token {
    refresh_token: String,
}

async fn login() -> HyveResult<SignedIn> {
    let user = Member { name: "ada".into() };
    auth::sign_in(&user, Client::Bearer).await
}
async fn refresh(input: Valid<Token>) -> HyveResult<SignedIn> {
    auth::refresh::<Member>(&input.into_inner().refresh_token).await
}
async fn logout() -> HyveResult<()> {
    auth::sign_out().await
}
async fn me(user: Ctx<Member>) -> HyveResult<String> {
    Ok(user.name.clone())
}

async fn server(db: &Db) -> TestClient {
    let sessions = DbSessions::new(db).await.unwrap();
    TestClient::new(
        OrbicApp::new()
            .provide(Cache::in_memory().with_sessions(sessions))
            .route(Method::Post, "/login", login)
            .route(Method::Post, "/refresh", refresh)
            .mount(
                "/me",
                component()
                    .wrap(AuthGuard::<Member>::require_user())
                    .get("/", me)
                    .delete("/", logout),
            ),
    )
}

async fn sign_in(server: &TestClient) -> SignedIn {
    let answer = server.post("/login").send().await;
    assert_eq!(answer.status(), 200, "{}", answer.text());
    answer.json()
}

async fn status(server: &TestClient, method: Method, tokens: &SignedIn) -> u16 {
    let bearer = format!("Bearer {}", tokens.access_token.as_ref().unwrap());
    let request = server
        .request(method, "/me")
        .header("authorization", &bearer);
    request.send().await.status().as_u16()
}

async fn spend(server: &TestClient, tokens: &SignedIn) -> Option<SignedIn> {
    let token = Token {
        refresh_token: tokens.refresh_token.clone().unwrap(),
    };
    let answer = server.post("/refresh").json(&token).send().await;
    match answer.status().as_u16() {
        200 => Some(answer.json()),
        401 => None,
        other => panic!("{other}: {}", answer.text()),
    }
}

/// A database that several pools can open.
enum Shared {
    Postgres(TempPostgres),
    Sqlite(std::path::PathBuf),
}

impl Shared {
    async fn postgres() -> Shared {
        let none = Migrations::default();
        Shared::Postgres(TempPostgres::with_migrations(&none).await.unwrap())
    }

    fn sqlite() -> Shared {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let name = format!("orbic-sessions-{}-{n}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        Shared::Sqlite(dir)
    }

    async fn open(&self) -> Db {
        let url = match self {
            Shared::Postgres(pg) => pg.url(),
            Shared::Sqlite(dir) => {
                format!("sqlite:{}?mode=rwc", dir.join("db.sqlite").display())
            }
        };
        Db::connect_with(&url, PoolConfig::default().max_connections(4))
            .await
            .unwrap()
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        if let Shared::Sqlite(dir) = self {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Runs a test on both engines.
macro_rules! both {
    ($($name:ident),+ $(,)?) => { $(mod $name {
        #[tokio::test]
        async fn postgres() {
            super::$name(super::Shared::postgres().await).await;
        }
        #[tokio::test]
        async fn sqlite() {
            super::$name(super::Shared::sqlite()).await;
        }
    })+ };
}

both!(
    a_restart_keeps_sessions_and_servers_share_them,
    a_refresh_token_is_spent_once,
    a_revoked_family_stays_dead,
    use_extends_a_session_with_few_writes,
    an_outage_is_not_a_sign_out,
    a_shorter_idle_time_applies_to_the_next_request,
    a_changed_user_signs_in_again,
);

projection!(Stored, "orbic_sessions", key: String, value: Vec<u8>, expires_at: i64);

async fn stored(db: &Db) -> Vec<Stored> {
    let sql = "SELECT key, value, expires_at FROM orbic_sessions ORDER BY key";
    Sql::<Stored>::new(sql, &["sqlite", "postgres"], &[], vec![])
        .fetch_all(db)
        .await
        .unwrap()
}

/// Moves every expiry, as if that much time had passed.
async fn wait(db: &Db, time: Duration) {
    let millis = i64::try_from(time.as_millis()).unwrap();
    let sql = "UPDATE orbic_sessions SET expires_at = expires_at - $1";
    Sql::<()>::new(sql, &["sqlite", "postgres"], &[], vec![bind(&millis)])
        .execute(db)
        .await
        .unwrap();
}

async fn a_restart_keeps_sessions_and_servers_share_them(shared: Shared) {
    // Both start on an empty database at the same moment.
    let (a_db, b_db) = (shared.open().await, shared.open().await);
    let (a, b) = tokio::join!(server(&a_db), server(&b_db));
    let tokens = sign_in(&a).await;
    assert_eq!(status(&a, Method::Get, &tokens).await, 200);
    assert_eq!(status(&b, Method::Get, &tokens).await, 200);

    // Only hashes are stored.
    let rows = stored(&a_db).await;
    assert_eq!(rows.len(), 2);
    for token in [&tokens.access_token, &tokens.refresh_token] {
        let token = token.as_ref().unwrap();
        for row in &rows {
            assert!(!row.key.contains(token));
            assert!(
                !row.value
                    .windows(token.len())
                    .any(|w| w == token.as_bytes())
            );
        }
    }

    a_db.close().await;
    drop(a);
    let restarted = server(&shared.open().await).await;
    assert_eq!(status(&restarted, Method::Get, &tokens).await, 200);
    // Signing out on one server applies to the next request on the other.
    assert_eq!(status(&restarted, Method::Delete, &tokens).await, 204);
    assert_eq!(status(&b, Method::Get, &tokens).await, 401);
    assert!(spend(&b, &tokens).await.is_none());

    // Tests sign in without a login route.
    let user = Member { name: "bob".into() };
    let client = b.as_user_async(user).await.unwrap();
    assert_eq!(client.get("/me").send().await.json::<String>(), "bob");
}

async fn a_refresh_token_is_spent_once(shared: Shared) {
    let (a, b) = (
        server(&shared.open().await).await,
        server(&shared.open().await).await,
    );
    // One after the other: the second pair works, until the copy shows up.
    let first = sign_in(&a).await;
    let second = spend(&b, &first).await.expect("a fresh pair");
    assert_eq!(status(&a, Method::Get, &second).await, 200);
    assert!(spend(&a, &first).await.is_none());
    assert_eq!(status(&b, Method::Get, &second).await, 401);
    assert!(spend(&b, &second).await.is_none());

    // At the same moment, on two servers.
    for round in 0..15 {
        let first = sign_in(&a).await;
        let answers = tokio::join!(
            spend(&a, &first),
            spend(&b, &first),
            spend(&a, &first),
            spend(&b, &first)
        );
        let fresh: Vec<_> = [answers.0, answers.1, answers.2, answers.3]
            .into_iter()
            .flatten()
            .collect();
        assert_eq!(fresh.len(), 1, "round {round}");
        assert_eq!(status(&b, Method::Get, &fresh[0]).await, 401, "{round}");
        assert_eq!(status(&b, Method::Get, &first).await, 401, "{round}");
    }
}

async fn a_revoked_family_stays_dead(shared: Shared) {
    let (a_db, b_db) = (shared.open().await, shared.open().await);
    let (a, b) = (server(&a_db).await, server(&b_db).await);
    for round in 0..40 {
        let tokens = sign_in(&a).await;
        let (_, signed_out) = tokio::join!(spend(&b, &tokens), status(&a, Method::Delete, &tokens));
        assert_eq!(signed_out, 204);
        assert_eq!(stored(&a_db).await.len(), 0, "round {round}");
    }
}

async fn use_extends_a_session_with_few_writes(shared: Shared) {
    let db = shared.open().await;
    let app = server(&db).await;
    let idle = AuthConfig::default().idle;
    let tokens = sign_in(&app).await;
    let before = stored(&db).await;
    for _ in 0..5 {
        assert_eq!(status(&app, Method::Get, &tokens).await, 200);
    }
    let after = stored(&db).await;
    assert!(
        before
            .iter()
            .zip(&after)
            .all(|(b, a)| b.expires_at == a.expires_at)
    );

    // Two minutes later a request writes the new expiry, so a session in use
    // outlives the idle time.
    for _ in 0..20 {
        wait(&db, Duration::from_secs(120)).await;
        assert_eq!(status(&app, Method::Get, &tokens).await, 200);
    }
    wait(&db, idle).await;
    assert_eq!(status(&app, Method::Get, &tokens).await, 401);

    // The next sign-in removes what expired: the session, not its refresh
    // token, which lives for 30 days.
    assert_eq!(stored(&db).await.len(), 2);
    sign_in(&app).await;
    assert_eq!(stored(&db).await.len(), 3);
}

async fn an_outage_is_not_a_sign_out(shared: Shared) {
    let db = shared.open().await;
    let app = server(&db).await;
    let tokens = sign_in(&app).await;
    db.close().await;
    let bearer = format!("Bearer {}", tokens.access_token.unwrap());
    let request = app.get("/me").header("authorization", &bearer);
    let answer = request.send().await;
    assert_eq!(answer.status(), 503, "{}", answer.text());
    assert!(answer.header("retry-after").is_some());
}

/// The same type name after a deployment, with another shape.
mod next {
    use super::*;
    #[model]
    #[derive(Debug, Clone)]
    pub struct Member {
        pub level: i64,
        pub name: String,
    }
    impl SessionUser for Member {
        fn principal(&self) -> String {
            self.name.clone()
        }
    }
}

async fn a_shorter_idle_time_applies_to_the_next_request(shared: Shared) {
    let db = shared.open().await;
    let tokens = sign_in(&server(&db).await).await;
    // The same database after a deployment that shortened the idle time.
    let minute = Duration::from_secs(60);
    let shorter = AuthConfig {
        idle: minute,
        ..AuthConfig::default()
    };
    let sessions = DbSessions::new(&db).await.unwrap();
    let next = TestClient::new(
        OrbicApp::new()
            .provide(Cache::in_memory().with_sessions(sessions))
            .provide(shorter)
            .mount(
                "/me",
                component()
                    .wrap(AuthGuard::<Member>::require_user())
                    .get("/", me),
            ),
    );
    assert_eq!(status(&next, Method::Get, &tokens).await, 200);
    wait(&db, minute).await;
    assert_eq!(status(&next, Method::Get, &tokens).await, 401);
}

async fn a_changed_user_signs_in_again(shared: Shared) {
    let db = shared.open().await;
    let tokens = sign_in(&server(&db).await).await;
    async fn level(user: Ctx<next::Member>) -> HyveResult<i64> {
        Ok(user.level)
    }
    async fn refresh(input: Valid<Token>) -> HyveResult<SignedIn> {
        auth::refresh::<next::Member>(&input.into_inner().refresh_token).await
    }
    let sessions = DbSessions::new(&db).await.unwrap();
    let next = TestClient::new(
        OrbicApp::new()
            .provide(Cache::in_memory().with_sessions(sessions))
            .route(Method::Post, "/refresh", refresh)
            .mount(
                "/me",
                component()
                    .wrap(AuthGuard::<next::Member>::require_user())
                    .get("/", level),
            ),
    );
    assert_eq!(status(&next, Method::Get, &tokens).await, 401);
    assert!(spend(&next, &tokens).await.is_none());
}

/// A database may default to a stricter isolation level, where a transaction
/// that waited does not see what it waited for.
#[tokio::test]
async fn revoking_works_under_repeatable_read() {
    let shared = Shared::postgres().await;
    let strict = "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET
        default_transaction_isolation TO ''repeatable read''', current_database()); END $$";
    shared.open().await.execute_script(strict).await.unwrap();
    a_revoked_family_stays_dead(shared).await;
}

/// A deployment may give its servers no right to create tables.
#[tokio::test]
async fn an_existing_table_needs_no_right_to_create() {
    let shared = Shared::postgres().await;
    let Shared::Postgres(pg) = &shared else {
        unreachable!()
    };
    let owner = shared.open().await;
    let role = format!("orbic_{}", Ulid::new().to_string().to_lowercase());
    // Before PostgreSQL 15 every role may create tables here.
    let create = format!(
        "REVOKE CREATE ON SCHEMA public FROM PUBLIC; CREATE ROLE {role} LOGIN PASSWORD '{role}'"
    );
    owner.execute_script(&create).await.unwrap();
    let url = pg.url();
    let (scheme, rest) = url.split_once("://").unwrap();
    let host = rest.split_once('@').map_or(rest, |(_, host)| host);
    let url = format!("{scheme}://{role}:{role}@{host}");

    // In a task, so that the role is dropped whatever happens there.
    let grant = format!("GRANT SELECT, INSERT, UPDATE, DELETE ON orbic_sessions TO {role}");
    let as_owner = owner.clone();
    let used = tokio::spawn(async move {
        let limited = Db::connect(&url).await.unwrap();
        assert!(
            DbSessions::new(&limited).await.is_err(),
            "it may not create"
        );
        DbSessions::new(&as_owner).await.unwrap();
        as_owner.execute_script(&grant).await.unwrap();
        let app = server(&limited).await;
        let tokens = sign_in(&app).await;
        assert_eq!(status(&app, Method::Get, &tokens).await, 200);
        assert!(spend(&app, &tokens).await.is_some());
        limited.close().await;
    })
    .await;
    let drop = format!("DROP OWNED BY {role}; DROP ROLE {role}");
    owner.execute_script(&drop).await.unwrap();
    used.unwrap();
}
