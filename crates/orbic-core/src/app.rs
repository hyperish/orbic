//! `OrbicApp`: the root component, assembly checks, and the request pipeline
//! (`docs/03-adapters-and-pipeline.md` §1).

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use hyve_api::{BoxFuture, ContextNeed, Method, ServerFnDescriptor, codes};
use hyve_core::{HyveError, Scope};
use orbic_cache::Cache;

use crate::caught::{catch_panic, publish};
use crate::component::{BackendComponent, Endpoint};
use crate::extract::Parts;
use crate::extract::RouteShape;
use crate::guard::GuardShape;
use crate::guard::{Guard, GuardCtx};
use crate::handler::Handler;
use crate::idempotency::{self, Gate};
use crate::request::{CredentialSlot, Rail, Request, Response, ResponseMeta};

/// The application: a root component plus assembly into a [`Pipeline`].
#[must_use = "build the app with `.build()`"]
#[derive(Default)]
pub struct OrbicApp {
    root: BackendComponent,
}

impl OrbicApp {
    /// An empty app.
    pub fn new() -> Self {
        Self::default()
    }

    /// Provides `value` to every route ([`BackendComponent::provide`]).
    pub fn provide<T: Send + Sync + 'static>(mut self, value: T) -> Self {
        self.root = self.root.provide(value);
        self
    }

    /// Whether [`provide`](Self::provide) was called with a `T`.
    pub fn provides<T: Send + Sync + 'static>(&self) -> bool {
        let wanted = ContextNeed::of::<T>().type_id;
        self.root.provides.iter().any(|(p, _)| p.type_id == wanted)
    }

    /// Runs `guard` before every route ([`BackendComponent::wrap`]).
    pub fn wrap(mut self, guard: impl Guard) -> Self {
        self.root = self.root.wrap(guard);
        self
    }

    /// Mounts a component under `prefix`.
    pub fn mount(mut self, prefix: &str, component: BackendComponent) -> Self {
        self.root = self.root.mount(prefix, component);
        self
    }

    /// Adds a route at the root.
    pub fn route<H: Handler<A>, A>(mut self, method: Method, path: &str, handler: H) -> Self {
        self.root = self.root.route(method, path, handler);
        self
    }

    /// Resolves the component tree: every `Ctx<T>` a handler takes must be
    /// provided above it (or by a guard around it), and no method and path
    /// may be registered twice. All problems are reported together.
    pub fn build(self) -> Result<Pipeline, AssemblyError> {
        let root = Scope::root();
        let mut cx = Assembly::default();
        let top = cx.walk(self.root, "", &root, &[], &[]);
        let mut problems = cx.problems;

        let mut seen: HashMap<(Method, &str), &'static str> = HashMap::new();
        for r in &cx.routes {
            if let Some(first) = seen.insert((r.method, r.pattern.as_str()), r.name) {
                problems.push(format!(
                    "{} {} is registered twice (`{first}` and `{}`)",
                    method_str(r.method),
                    r.pattern,
                    r.name
                ));
            }
        }

        let mut router = matchit::Router::new();
        let mut paths: Vec<Vec<usize>> = Vec::new();
        let mut path_index: HashMap<String, usize> = HashMap::new();
        for (i, r) in cx.routes.iter().enumerate() {
            match path_index.get(&r.pattern) {
                Some(&p) => paths[p].push(i),
                None => {
                    if let Err(e) = router.insert(r.pattern.clone(), paths.len()) {
                        problems.push(format!("{} {}: {e}", method_str(r.method), r.pattern));
                        continue;
                    }
                    path_index.insert(r.pattern.clone(), paths.len());
                    paths.push(vec![i]);
                }
            }
        }
        let mut by_fn_id = HashMap::new();
        for (i, r) in cx.routes.iter().enumerate() {
            if let Some(d) = r.server_fn
                && by_fn_id.insert(d.id, i).is_some()
            {
                problems.push(format!(
                    "`#[server]` function `{}` is registered twice",
                    d.id
                ));
            }
        }
        if !problems.is_empty() {
            return Err(AssemblyError { problems });
        }
        Ok(Pipeline {
            inner: Arc::new(Inner {
                #[cfg(feature = "jobs")]
                timers: cx.timers,
                router,
                paths,
                routes: cx.routes,
                by_fn_id,
                root,
                top,
                state: Shutdown::default(),
            }),
        })
    }
}

/// Why an app could not be assembled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssemblyError {
    problems: Vec<String>,
}

impl AssemblyError {
    /// One line per problem.
    pub fn problems(&self) -> &[String] {
        &self.problems
    }
}

impl fmt::Display for AssemblyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the orbic app cannot be assembled")?;
        for p in &self.problems {
            write!(f, "\n  - {p}")?;
        }
        Ok(())
    }
}

impl std::error::Error for AssemblyError {}

/// A matched route and its decoded path parameters.
type Matched<'a> = (&'a Route, Vec<(String, String)>);

type BoundGuard = (Arc<dyn Guard>, Arc<str>);

struct Route {
    method: Method,
    pattern: String,
    name: &'static str,
    endpoint: Endpoint,
    describe: crate::component::Describe,
    scope: Scope,
    guards: Vec<BoundGuard>,
    server_fn: Option<&'static ServerFnDescriptor>,
    take: Option<crate::component::TakeRequest>,
}

#[derive(Default)]
struct Assembly {
    #[cfg(feature = "jobs")]
    timers: Vec<crate::ScheduledTask>,
    routes: Vec<Route>,
    problems: Vec<String>,
    /// Components walked so far: keeps guard keys of siblings at one prefix
    /// apart, and stays the same across replicas built from the same code.
    components: usize,
}

impl Assembly {
    fn walk(
        &mut self,
        c: BackendComponent,
        prefix: &str,
        parent: &Scope,
        guards: &[BoundGuard],
        provided: &[ContextNeed],
    ) -> Scope {
        let scope = parent.child();
        let component = self.components;
        self.components += 1;
        let mut provided = provided.to_vec();
        for (need, provide) in c.provides {
            provide(&scope);
            provided.push(need);
        }
        #[cfg(feature = "jobs")]
        for timer in c.timers {
            match timer.assemble(prefix, &scope) {
                Ok(task) if self.timers.iter().any(|t| t.name == task.name) => self
                    .problems
                    .push(format!("duplicate schedule `{}`", task.name)),
                Ok(task) => self.timers.push(task),
                Err(e) => self
                    .problems
                    .push(format!("schedule at `{prefix}`: {}", e.message())),
            }
        }
        let mut guards = guards.to_vec();
        for g in c.guards {
            for need in g.needs() {
                if !provided.iter().any(|p| p.type_id == need.type_id) {
                    self.problems.push(format!(
                        "guard `{}` wrapped at `{}` takes `{}`, but nothing provides it there \
                         (provide it with `.provide(...)` on that component or one it is mounted under)",
                        g.name(),
                        if prefix.is_empty() { "/" } else { prefix },
                        need.type_name
                    ));
                }
            }
            provided.extend(g.provides());
            let guard_key: Arc<str> =
                format!("{prefix}#{component}.{}:{}", guards.len(), g.name()).into();
            guards.push((g, guard_key));
        }
        let has_cache = provided
            .iter()
            .any(|p| p.type_id == ContextNeed::of::<Cache>().type_id);
        for r in c.routes {
            let Some(pattern) = join(prefix, &r.path) else {
                self.problems.push(format!(
                    "{} {:?} (`{}`): paths start with `/`",
                    method_str(r.method),
                    r.path,
                    r.name
                ));
                continue;
            };
            for need in &r.needs {
                if !provided.iter().any(|p| p.type_id == need.type_id) {
                    self.problems.push(format!(
                        "{} {pattern}: `{}` takes `Ctx<{}>`, but nothing provides it here \
                         (provide it with `.provide(...)` on this component or one it is mounted under, \
                         or wrap a guard that provides it)",
                        method_str(r.method),
                        r.name,
                        need.type_name
                    ));
                }
            }
            if r.method == Method::Post && !has_cache {
                self.problems.push(format!(
                    "POST {pattern}: `POST` routes accept `Idempotency-Key`, which needs a `Cache` \
                     provided here or above (`.provide(Cache::in_memory())`)"
                ));
            }
            self.routes.push(Route {
                method: r.method,
                pattern,
                name: r.name,
                endpoint: r.endpoint,
                describe: r.describe,
                scope: scope.clone(),
                guards: guards.clone(),
                server_fn: r.server_fn,
                take: r.take,
            });
        }
        for (p, child) in c.children {
            match join(prefix, &p) {
                Some(next) if p.starts_with('/') => {
                    let next = if next == "/" { String::new() } else { next };
                    self.walk(child, &next, &scope, &guards, &provided);
                }
                _ => self
                    .problems
                    .push(format!("mount prefix {p:?}: prefixes start with `/`")),
            }
        }
        scope
    }
}

/// `prefix` + `path`, both starting with `/` (the prefix may be empty).
fn join(prefix: &str, path: &str) -> Option<String> {
    if !path.starts_with('/') {
        return None;
    }
    let prefix = prefix.trim_end_matches('/');
    Some(match (prefix, path) {
        ("", p) => p.to_owned(),
        (pre, "/") => pre.to_owned(),
        (pre, p) => format!("{pre}{p}"),
    })
}

fn method_str(m: Method) -> &'static str {
    match m {
        Method::Get => "GET",
        Method::Post => "POST",
        Method::Patch => "PATCH",
        Method::Delete => "DELETE",
    }
}

/// The assembled app. Cheap to clone; every adapter and test client calls
/// [`dispatch`](Pipeline::dispatch).
#[derive(Clone)]
pub struct Pipeline {
    inner: Arc<Inner>,
}

struct Inner {
    #[cfg(feature = "jobs")]
    timers: Vec<crate::ScheduledTask>,
    router: matchit::Router<usize>,
    /// Route indexes per path pattern.
    paths: Vec<Vec<usize>>,
    routes: Vec<Route>,
    by_fn_id: HashMap<&'static str, usize>,
    root: Scope,
    /// The root component's scope (values `OrbicApp::provide` gave).
    top: Scope,
    state: Shutdown,
}

/// A registered route, for documentation generators.
#[derive(Clone)]
pub struct RouteInfo<'a> {
    /// The method.
    pub method: Method,
    /// The full pattern (`/v1/projects/{id}`).
    pub pattern: &'a str,
    /// The handler's name.
    pub name: &'static str,
    /// The `#[server]` contract, for routes added with `handle`.
    pub server_fn: Option<&'static ServerFnDescriptor>,
    /// What the guards around the route add, outermost first.
    pub guards: Vec<GuardShape>,
    describe: &'a crate::component::Describe,
}

impl RouteInfo<'_> {
    /// What the route reads and answers; named types are registered in
    /// `registry`.
    pub fn shape(&self, registry: &mut hyve_validate::SchemaRegistry) -> RouteShape {
        (self.describe)(registry)
    }
}

impl std::fmt::Debug for RouteInfo<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RouteInfo")
            .field("method", &self.method)
            .field("pattern", &self.pattern)
            .field("name", &self.name)
            .field("guards", &self.guards)
            .finish_non_exhaustive()
    }
}

impl Pipeline {
    /// Component timers in declaration order. Test clients do not start them.
    #[cfg(feature = "jobs")]
    pub fn schedules(&self) -> &[crate::ScheduledTask] {
        &self.inner.timers
    }
    /// The registered routes in registration order.
    pub fn routes(&self) -> impl Iterator<Item = RouteInfo<'_>> {
        self.inner.routes.iter().map(|r| RouteInfo {
            method: r.method,
            pattern: &r.pattern,
            name: r.name,
            server_fn: r.server_fn,
            guards: r.guards.iter().map(|(g, _)| g.describe()).collect(),
            describe: &r.describe,
        })
    }

    /// Runs a request through routing, guards, extraction and the handler.
    /// A panic in any of them is an `Internal` error, like any other fault.
    pub fn dispatch(&self, request: Request) -> BoxFuture<'static, Response> {
        let inner = self.inner.clone();
        Box::pin(async move { inner.dispatch(request).await })
    }

    /// Runs a `#[server]` call in process (`hyve/docs/03-adapters-and-pipeline.md`
    /// §3.2): the typed request model goes through routing, guards and the
    /// handler without serialization, and a successful response is
    /// [`Payload::Value`](crate::Payload::Value) (or `Empty` for `()`).
    /// `meta` carries the credential and correlation ID; its `server_fn`
    /// is set from the call.
    pub fn dispatch_call(
        &self,
        call: hyve_api::Call,
        mut meta: crate::RequestMeta,
    ) -> BoxFuture<'static, Response> {
        let d = call.descriptor();
        let route = self
            .inner
            .by_fn_id
            .get(d.id)
            .map(|&i| &self.inner.routes[i]);
        let taken = match route.and_then(|r| r.take.map(|take| (r, take))) {
            Some((r, take)) => take(call).map(|v| (r.pattern.clone(), v)).map_err(|_| {
                HyveError::internal(format!(
                    "the in-process call of `{}` carries another request type than the registered function",
                    d.id
                ))
            }),
            None => Err(framework_error(
                "route_not_found",
                format!(
                    "no route for the `#[server]` function `{}`; register it with `.handle(...)`",
                    d.id
                ),
            )),
        };
        meta.server_fn = Some((d.id.to_owned(), d.fingerprint));
        match taken {
            Ok((path, value)) => self.dispatch(Request {
                method: d.method,
                path,
                query: String::new(),
                rail: Rail::InProcess,
                body: crate::Body::Value(value),
                meta,
            }),
            Err(e) => {
                let request_id = meta.request_id.unwrap_or_default();
                let e = e.to_public().with_request_id(request_id.clone());
                Box::pin(async move {
                    Response {
                        rail: Rail::InProcess,
                        request_id,
                        outcome: Err(e),
                        meta: ResponseMeta::default(),
                    }
                })
            }
        }
    }

    /// Whether any API method is registered for this concrete path.
    pub fn owns_path(&self, path: &str) -> bool {
        self.inner.router.at(path).is_ok()
    }

    /// The pattern of the API route at this concrete path, whatever its
    /// methods (`/v1/projects/{id}`).
    pub fn route_pattern(&self, path: &str) -> Option<&str> {
        let matched = self.inner.router.at(path).ok()?;
        let route = *self.inner.paths[*matched.value].first()?;
        Some(&self.inner.routes[route].pattern)
    }

    /// Opens the span of a request for an adapter that records its outcome,
    /// under `remote` when the caller sent a trace. Pass its context on as
    /// [`RequestMeta::span`](crate::RequestMeta::span). It reports to the
    /// `Tracer` at the app's root.
    pub fn request_span(
        &self,
        id: hyve_core::RequestId,
        remote: Option<hyve_trace::TraceParent>,
        name: impl Into<String>,
    ) -> hyve_trace::Span {
        hyve_trace::Span::incoming(&self.inner.top, id, remote, name)
    }

    /// Starts a request on a transport adapter, including graceful shutdown
    /// accounting, tracing (under `trace_parent`) and inherited providers
    /// until the body is dropped.
    pub fn adapter_request(
        &self,
        id: hyve_core::RequestId,
        route: &str,
        trace_parent: Option<hyve_trace::TraceParent>,
    ) -> hyve_core::HyveResult<AdapterRequest> {
        self.inner.state.in_flight.fetch_add(1, Ordering::SeqCst);
        let request = AdapterRequest {
            pipeline: self.clone(),
            span: self.request_span(id, trace_parent, route),
        };
        if !self.is_accepting() {
            return Err(
                HyveError::infra("service_unavailable", "server is shutting down").retryable(true),
            );
        }
        Ok(request)
    }

    /// Stops accepting requests: new ones fail with a retryable
    /// `service_unavailable`. Requests already running continue.
    pub fn begin_shutdown(&self) {
        self.inner.state.accepting.store(false, Ordering::SeqCst);
        self.inner.state.wake();
    }

    /// Whether the pipeline still accepts requests (`false` after
    /// [`begin_shutdown`](Self::begin_shutdown)).
    pub fn is_accepting(&self) -> bool {
        self.inner.state.accepting.load(Ordering::SeqCst)
    }

    /// A value provided at the app's root (`OrbicApp::provide`), for test
    /// clients and adapters.
    pub fn provided<T: Send + Sync + 'static>(&self) -> Option<hyve_core::Ctx<T>> {
        self.inner.top.get::<T>()
    }

    /// Every `T` the app provides, at its root or in a component (a value
    /// some routes see hides nothing here); each provided value once.
    pub fn provided_anywhere<T: Send + Sync + 'static>(&self) -> Vec<hyve_core::Ctx<T>> {
        let mut found: Vec<hyve_core::Ctx<T>> = Vec::new();
        let scopes =
            std::iter::once(&self.inner.top).chain(self.inner.routes.iter().map(|r| &r.scope));
        for scope in scopes {
            if let Some(value) = scope.get::<T>()
                && !found
                    .iter()
                    .any(|f| Arc::ptr_eq(hyve_core::Ctx::arc(f), hyve_core::Ctx::arc(&value)))
            {
                found.push(value);
            }
        }
        found
    }

    /// Requests currently running.
    pub fn in_flight(&self) -> usize {
        self.inner.state.in_flight.load(Ordering::SeqCst)
    }

    /// Completes when no request is running. Combine with a timer and
    /// [`cancel_in_flight`](Self::cancel_in_flight) for a shutdown deadline.
    pub fn idle(&self) -> Idle {
        Idle {
            inner: self.inner.clone(),
        }
    }

    /// Cancels the scope of every running request (and of the app); handlers
    /// observe it through their scope's cancellation token.
    pub fn cancel_in_flight(&self) {
        self.inner.root.cancellation().cancel();
    }
}

#[derive(Default)]
struct Shutdown {
    accepting: AtomicBoolTrue,
    in_flight: AtomicUsize,
    waiters: Mutex<Vec<Waker>>,
}

/// An `AtomicBool` that starts `true`.
struct AtomicBoolTrue(AtomicBool);

impl Default for AtomicBoolTrue {
    fn default() -> Self {
        AtomicBoolTrue(AtomicBool::new(true))
    }
}

impl std::ops::Deref for AtomicBoolTrue {
    type Target = AtomicBool;
    fn deref(&self) -> &AtomicBool {
        &self.0
    }
}

impl Shutdown {
    fn wake(&self) {
        for w in self
            .waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            w.wake();
        }
    }
}

/// An adapter request scope that stays live while its response is streamed.
pub struct AdapterRequest {
    pipeline: Pipeline,
    span: hyve_trace::Span,
}
impl AdapterRequest {
    /// Scope shared with authorization and the response producer.
    pub fn scope(&self) -> &Scope {
        self.span.scope()
    }
}
impl Drop for AdapterRequest {
    fn drop(&mut self) {
        drop(InFlight(&self.pipeline.inner.state))
    }
}

/// What a request runs in: a span of its own, or a scope under the span its
/// adapter opened. Both are disposed of with the request, which cancels what
/// it started.
enum Running {
    Own(hyve_trace::Span),
    Under(Scope),
}

impl Running {
    fn scope(&self) -> &Scope {
        match self {
            Running::Own(span) => span.scope(),
            Running::Under(scope) => scope,
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Running::Under(scope) = self {
            scope.dispose();
        }
    }
}

/// Counts a running request until dropped.
struct InFlight<'a>(&'a Shutdown);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if self.0.in_flight.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.wake();
        }
    }
}

/// Future returned by [`Pipeline::idle`].
pub struct Idle {
    inner: Arc<Inner>,
}

impl Future for Idle {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let state = &self.inner.state;
        if state.in_flight.load(Ordering::SeqCst) == 0 {
            return Poll::Ready(());
        }
        state
            .waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(cx.waker().clone());
        if state.in_flight.load(Ordering::SeqCst) == 0 {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

fn framework_error(code: &'static str, message: String) -> HyveError {
    HyveError::domain(code, message)
}

impl Inner {
    async fn dispatch(&self, req: Request) -> Response {
        let request_id = req.meta.request_id.clone().unwrap_or_default();
        let rail = req.rail;
        let mut meta = ResponseMeta::default();
        let outcome = if self.state.accepting.load(Ordering::SeqCst) {
            self.state.in_flight.fetch_add(1, Ordering::SeqCst);
            let _counted = InFlight(&self.state);
            catch_panic(self.run(req, &mut meta, &request_id))
                .await
                .unwrap_or_else(Err)
        } else {
            Err(
                HyveError::infra("service_unavailable", "the server is shutting down")
                    .retryable(true),
            )
        };
        Response {
            rail,
            outcome: outcome.map_err(|e| publish(e, &request_id)),
            request_id,
            meta,
        }
    }

    async fn run(
        &self,
        req: Request,
        meta: &mut ResponseMeta,
        request_id: &hyve_core::RequestId,
    ) -> Result<crate::request::Payload, HyveError> {
        let (route, params) = self.find(&req)?;
        let running = match &req.meta.span {
            Some(opened) if self.reports_to_root(&route.scope) => {
                let scope = route.scope.child();
                scope.provide(opened.clone()).provide(request_id.clone());
                Running::Under(scope)
            }
            opened => Running::Own(hyve_trace::Span::incoming(
                &route.scope,
                request_id.clone(),
                match opened {
                    Some(opened) => Some(opened.trace_parent()),
                    None => req.meta.trace_parent,
                },
                &route.pattern,
            )),
        };
        let scope = running.scope();
        let slot = std::sync::Arc::new(CredentialSlot::default());
        scope.provide_arc(slot.clone());
        scope
            .scoped(async {
                let method = route.server_fn.map_or(route.method, |d| d.method);
                {
                    let mut cx = GuardCtx {
                        scope,
                        guard_key: "",
                        method,
                        path: &req.path,
                        route: &route.pattern,
                        meta: &req.meta,
                        response: meta,
                    };
                    for (g, key) in &route.guards {
                        cx.guard_key = key;
                        g.check(&mut cx).await?;
                    }
                }
                let reservation = if method == Method::Post {
                    let prepared = idempotency::prepare(scope, &req)?;
                    match idempotency::begin(prepared, meta).await? {
                        Ok(Gate::Pass) => None,
                        Ok(Gate::Run(r)) => Some(r),
                        Err(replayed) => return Ok(replayed),
                    }
                } else {
                    None
                };
                let parts = Parts {
                    path: req.path,
                    scope: scope.clone(),
                    rail: req.rail,
                    params,
                    query: req.query,
                    body: req.body,
                    meta: req.meta,
                };
                let outcome = (route.endpoint)(parts).await;
                if let Some(r) = reservation {
                    let encoded = idempotency::encode(&outcome)?;
                    r.finish(encoded).await?;
                }
                if outcome.is_ok()
                    && let Some(update) = slot.take()
                {
                    meta.credential_update = Some(update);
                }
                outcome
            })
            .await
    }

    /// Whether `scope` has the root's `Tracer`. A component with its own needs
    /// a span of its own there: its logs would otherwise belong to one that
    /// only the root's saw open.
    fn reports_to_root(&self, scope: &Scope) -> bool {
        let tracer = |scope: &Scope| scope.get::<hyve_trace::Tracer>();
        match (tracer(&self.top), tracer(scope)) {
            (Some(root), Some(own)) => {
                Arc::ptr_eq(hyve_core::Ctx::arc(&root), hyve_core::Ctx::arc(&own))
            }
            (root, own) => root.is_none() && own.is_none(),
        }
    }

    /// Route matching, including the fast rail's function and schema checks,
    /// before any guard runs.
    fn find(&self, req: &Request) -> Result<Matched<'_>, HyveError> {
        if req.rail == Rail::InProcess {
            let id = req
                .meta
                .server_fn
                .as_ref()
                .map(|(id, _)| id.as_str())
                .unwrap_or_default();
            let route = self.by_fn_id.get(id).map(|&i| &self.routes[i]).ok_or_else(|| {
                framework_error(
                    "route_not_found",
                    format!("no route for the `#[server]` function `{id}`; register it with `.handle(...)`"),
                )
            })?;
            return Ok((route, Vec::new()));
        }
        let matched = self.router.at(&req.path).map_err(|_| {
            framework_error("route_not_found", format!("no route for {}", req.path))
        })?;
        let params = matched
            .params
            .iter()
            .map(|(k, v)| Ok((k.to_owned(), percent_decode_path(v)?)))
            .collect::<Result<Vec<_>, HyveError>>()?;
        let candidates = &self.paths[*matched.value];
        if req.rail == Rail::Fast {
            let Some((id, fingerprint)) = &req.meta.server_fn else {
                return Err(framework_error(
                    codes::UNSUPPORTED_MEDIA_TYPE,
                    "binary requests must name a `#[server]` function".into(),
                ));
            };
            let route = candidates
                .iter()
                .map(|&i| &self.routes[i])
                .find(|r| r.server_fn.is_some_and(|d| d.id == id))
                .ok_or_else(|| {
                    framework_error(
                        codes::UNSUPPORTED_MEDIA_TYPE,
                        format!(
                            "{} has no `#[server]` function `{id}` taking binary requests",
                            req.path
                        ),
                    )
                })?;
            let d = route.server_fn.expect("found by its descriptor");
            if d.fingerprint != *fingerprint {
                return Err(framework_error(
                    codes::SCHEMA_MISMATCH,
                    format!(
                        "`{id}` has schema {}, the request was built for {fingerprint:016x}",
                        d.fingerprint_hex()
                    ),
                ));
            }
            return Ok((route, params));
        }
        match candidates
            .iter()
            .map(|&i| &self.routes[i])
            .find(|r| r.method == req.method)
        {
            Some(r) => Ok((r, params)),
            None => {
                let allowed: Vec<&str> = candidates
                    .iter()
                    .map(|&i| method_str(self.routes[i].method))
                    .collect();
                Err(framework_error(
                    "method_not_allowed",
                    format!(
                        "{} {} is not allowed; use {}",
                        method_str(req.method),
                        req.path,
                        allowed.join(", ")
                    ),
                )
                .with_detail("allowed", allowed.join(", ")))
            }
        }
    }
}

fn percent_decode_path(s: &str) -> Result<String, HyveError> {
    if !s.contains('%') {
        return Ok(s.to_owned());
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let byte = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok());
            let Some(byte) = byte else {
                return Err(HyveError::invalid_request(format!(
                    "invalid percent-encoding in `{s}`"
                )));
            };
            out.push(byte);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| HyveError::invalid_request(format!("`{s}` is not valid UTF-8 once decoded")))
}
