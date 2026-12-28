//! Where execution starts: HTTP routes, commands and task consumers, found by the
//! shapes the common frameworks register them in, and each program's `main`.

use std::rc::Rc;

use crate::value::Val;

/// Decorators and functions that register an HTTP route, by its method.
pub(crate) const HTTP_METHODS: [&str; 7] =
    ["get", "post", "put", "patch", "delete", "head", "options"];

/// A handler registered for a path.
#[derive(Debug)]
pub(crate) struct Route {
    /// Upper case; `ANY` when the framework does not say.
    pub(crate) methods: Vec<String>,
    pub(crate) path: String,
    /// The handler, or a class whose methods are named for HTTP methods.
    pub(crate) handler: Rc<Val>,
    /// The router it is registered on, whose prefix comes before `path`.
    pub(crate) router: Option<Rc<Val>>,
}

/// `router = APIRouter(prefix="/users")`.
#[derive(Debug)]
pub(crate) struct Router {
    pub(crate) module: usize,
    pub(crate) name: String,
    pub(crate) prefix: String,
}

/// `app.include_router(users.router, prefix="/api")`, `path("api/", include("api.urls"))`.
#[derive(Debug)]
pub(crate) struct Include {
    /// The router it is included in.
    pub(crate) into: Option<Rc<Val>>,
    pub(crate) router: Rc<Val>,
    pub(crate) prefix: String,
    /// Flask's `register_blueprint(url_prefix=..)` replaces the blueprint's own.
    pub(crate) replaces: bool,
}

/// A command (`cli`) or a queue's consumer.
#[derive(Debug)]
pub(crate) struct Named {
    pub(crate) kind: &'static str,
    pub(crate) label: String,
    pub(crate) unit: usize,
}

#[derive(Debug, Default)]
pub(crate) struct Routes {
    pub(crate) http: Vec<Route>,
    pub(crate) routers: Vec<Router>,
    pub(crate) includes: Vec<Include>,
    pub(crate) named: Vec<Named>,
}

/// A path as a URL: `/api` and `users/` → `/api/users/`.
pub(crate) fn join(prefix: &str, path: &str) -> String {
    let mut joined = prefix.trim_end_matches('/').to_owned();
    if !path.is_empty() {
        joined.push('/');
        joined.push_str(path.trim_start_matches('/'));
    }
    if joined.starts_with('/') {
        joined
    } else {
        format!("/{joined}")
    }
}
