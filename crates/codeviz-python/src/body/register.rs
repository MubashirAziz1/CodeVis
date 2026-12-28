//! Recognizing where frameworks are told what to run: route decorators and calls,
//! routers and what includes them, commands and task queues.

use std::rc::Rc;

use tree_sitter::Node;

use super::{Frame, Walker};
use crate::{
    routes::{HTTP_METHODS, Include, Named, Route, Router, join},
    syntax::{arguments, keyword, last_name, named, positional},
    value::{Import, Val},
};

impl<'t> Walker<'_, '_, 't> {
    /// What a function's decorators register it as.
    pub(super) fn registered(&mut self, unit: usize, name: &str, decorators: &[Node<'t>]) {
        for decorator in decorators {
            let called = decorator.kind() == "call";
            let function = decorator
                .child_by_field_name("function")
                .unwrap_or(*decorator);
            let verb = last_name(function, self.file.source);
            let owner = function.child_by_field_name("object");
            let path = positional(*decorator)
                .first()
                .copied()
                .or_else(|| keyword(*decorator, "path", self.file.source))
                .or_else(|| keyword(*decorator, "rule", self.file.source))
                .and_then(|p| self.string(p));
            let handler = Rc::new(Val::Function(unit));
            let is_http = HTTP_METHODS.contains(&verb);
            if called && (is_http || matches!(verb, "route" | "api_route" | "websocket")) {
                // A route's path says which `get` this is: `@app.get("/users")`.
                if let (Some(owner), Some(path)) = (owner, path) {
                    let methods = match verb {
                        "websocket" => vec!["WEBSOCKET".to_owned()],
                        _ if is_http => vec![verb.to_uppercase()],
                        _ => self.methods(*decorator, "GET"),
                    };
                    let router = Some(self.value(owner));
                    self.ex.out.routes.http.push(Route {
                        methods,
                        path,
                        handler,
                        router,
                    });
                }
                continue;
            }
            let label = |given: Option<String>| given.unwrap_or_else(|| name.replace('_', "-"));
            let named = match verb {
                "command" => {
                    let given = path.or_else(|| {
                        keyword(*decorator, "name", self.file.source).and_then(|n| self.string(n))
                    });
                    Some(("cli", format!("cli {}", label(given))))
                }
                "task" | "shared_task" | "actor" | "periodic_task"
                    if owner.is_some() || verb != "task" =>
                {
                    let given = keyword(*decorator, "name", self.file.source)
                        .and_then(|n| self.string(n))
                        .unwrap_or_else(|| name.to_owned());
                    Some(("consumer", format!("task {given}")))
                }
                _ => None,
            };
            if let Some((kind, label)) = named {
                self.ex.out.routes.named.push(Named { kind, label, unit });
            }
        }
    }

    /// `methods=["GET", "POST"]`.
    fn methods(&self, call: Node<'t>, otherwise: &str) -> Vec<String> {
        let given: Vec<String> = keyword(call, "methods", self.file.source)
            .map(named)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|m| self.string(m))
            .map(|m| m.to_uppercase())
            .collect();
        if given.is_empty() {
            vec![otherwise.to_owned()]
        } else {
            given
        }
    }

    /// `router = APIRouter(prefix="/users")`, `bp = Blueprint("users", __name__, url_prefix=..)`.
    pub(super) fn router(&mut self, name: &str, value: Node<'t>) {
        if value.kind() != "call" || self.frame != Frame::Module {
            return;
        }
        let class = value
            .child_by_field_name("function")
            .map_or("", |f| last_name(f, self.file.source));
        let argument = match class {
            "APIRouter" => "prefix",
            "Blueprint" => "url_prefix",
            _ => return,
        };
        let prefix = keyword(value, argument, self.file.source)
            .and_then(|p| self.string(p))
            .unwrap_or_default();
        self.ex.out.routes.routers.push(Router {
            module: self.file.module,
            name: name.to_owned(),
            prefix,
        });
    }

    /// Calls that register a handler, or include one router in another.
    pub(super) fn route_call(&mut self, node: Node<'t>, function: Node<'t>, name: &str) {
        let given = positional(node);
        let source = self.file.source;
        let owner = function.child_by_field_name("object");
        match name {
            "include_router" | "register_blueprint" => {
                let (Some(router), Some(owner)) = (given.first(), owner) else {
                    return;
                };
                let flask = name == "register_blueprint";
                let argument = if flask { "url_prefix" } else { "prefix" };
                let prefix = keyword(node, argument, source).and_then(|p| self.string(p));
                let include = Include {
                    into: Some(self.value(owner)),
                    router: self.value(*router),
                    replaces: flask && prefix.is_some(),
                    prefix: prefix.unwrap_or_default(),
                };
                self.ex.out.routes.includes.push(include);
            }
            // Starlette and aiohttp: `Route("/", index)`, `web.get("/", index)`,
            // `app.add_route("/", index)`, `app.router.add_get("/", index)`.
            "Route" | "add_route" | "add_api_route" | "add_url_rule" => {
                let path = given
                    .iter()
                    .copied()
                    .find_map(|a| self.string(a).filter(|p| p.starts_with('/')))
                    .or_else(|| keyword(node, "rule", source).and_then(|p| self.string(p)));
                let handler = keyword(node, "endpoint", source)
                    .filter(|h| h.kind() != "string")
                    .or_else(|| keyword(node, "view_func", source))
                    .or_else(|| {
                        given
                            .iter()
                            .copied()
                            .find(|a| matches!(a.kind(), "identifier" | "attribute" | "call"))
                    });
                // aiohttp names the method first: `add_route("GET", "/", index)`.
                let method = given
                    .first()
                    .and_then(|m| self.string(*m))
                    .filter(|m| HTTP_METHODS.contains(&m.to_lowercase().as_str()));
                if let (Some(path), Some(handler)) = (path, handler) {
                    let methods = match method {
                        Some(method) => vec![method.to_uppercase()],
                        None => self.methods(node, "GET"),
                    };
                    self.add_route(methods, path, handler, owner);
                }
            }
            _ => {
                let verb = name.strip_prefix("add_").unwrap_or(name);
                let on = owner.map_or("", |o| last_name(o, source));
                let registers =
                    HTTP_METHODS.contains(&verb) && (name != verb || on == "web") && !on.is_empty();
                if registers
                    && let [path, handler, ..] = given.as_slice()
                    && let Some(path) = self.string(*path)
                {
                    self.add_route(vec![verb.to_uppercase()], path, *handler, None);
                }
            }
        }
    }

    fn add_route(
        &mut self,
        methods: Vec<String>,
        path: String,
        handler: Node<'t>,
        router: Option<Node<'t>>,
    ) {
        let handler = self.handler_value(handler);
        let router = router.map(|r| self.value(r));
        self.ex.out.routes.http.push(Route {
            methods,
            path,
            handler,
            router,
        });
    }

    /// `views.Users.as_view()` is handled by `views.Users`.
    fn handler_value(&self, handler: Node<'t>) -> Rc<Val> {
        let class = (handler.kind() == "call")
            .then(|| handler.child_by_field_name("function"))
            .flatten()
            .filter(|f| last_name(*f, self.file.source) == "as_view")
            .and_then(|f| f.child_by_field_name("object"));
        self.value(class.unwrap_or(handler))
    }

    /// Django's `urlpatterns = [path("users/", views.users), path("api/", include(..))]`.
    /// `around` is the prefix of the `include([..])` the list is in.
    pub(super) fn url_patterns(&mut self, list: Node<'t>, around: Option<&str>) {
        let around = around.unwrap_or_default();
        let calls: Vec<Node<'t>> = named(list)
            .into_iter()
            .flat_map(|item| match item.kind() {
                "list" | "tuple" => named(item),
                _ => vec![item],
            })
            .filter(|item| item.kind() == "call")
            .collect();
        for call in calls {
            let is_path = call.child_by_field_name("function").is_some_and(|f| {
                matches!(last_name(f, self.file.source), "path" | "re_path" | "url")
            });
            let given = positional(call);
            let (true, [path, view, ..]) = (is_path, given.as_slice()) else {
                continue;
            };
            let Some(path) = self.string(*path) else {
                continue;
            };
            let path = path
                .trim_start_matches('^')
                .trim_end_matches('$')
                .to_owned();
            let path = if around.is_empty() {
                path
            } else {
                join(around, &path)
            };
            let included = (view.kind() == "call")
                .then(|| view.child_by_field_name("function"))
                .flatten()
                .filter(|f| last_name(*f, self.file.source) == "include");
            if included.is_none() {
                let handler = self.handler_value(*view);
                self.ex.out.routes.http.push(Route {
                    methods: vec!["ANY".to_owned()],
                    path,
                    handler,
                    router: Some(self.this_module()),
                });
                continue;
            }
            let Some(target) = arguments(*view).first().copied() else {
                continue;
            };
            let target = match target.kind() {
                "tuple" => target.named_child(0).unwrap_or(target),
                _ => target,
            };
            let router = match target.kind() {
                "list" => {
                    self.url_patterns(target, Some(&path));
                    continue;
                }
                "string" => Rc::new(Val::Import(Import {
                    module: self.file.module,
                    level: 0,
                    path: self
                        .string(target)
                        .unwrap_or_default()
                        .split('.')
                        .map(str::to_owned)
                        .collect(),
                    name: None,
                })),
                _ => self.value(target),
            };
            let into = Some(self.this_module());
            self.ex.out.routes.includes.push(Include {
                into,
                router,
                prefix: path,
                replaces: false,
            });
        }
    }

    /// The module itself, which is what Django includes.
    fn this_module(&self) -> Rc<Val> {
        let path = self
            .ex
            .out
            .modules
            .get(self.file.module)
            .map(|m| m.path.clone())
            .unwrap_or_default();
        Rc::new(Val::Import(Import {
            module: self.file.module,
            level: 0,
            path,
            name: None,
        }))
    }
}
