//! How a callee treats a function passed to it, judged by its name.

use codeviz_ir::Mode;

/// Callees that run a function, or a coroutine made for them, concurrently.
const SPAWNERS: [&str; 17] = [
    "create_task",
    "ensure_future",
    "start_soon",
    "submit",
    "run_in_executor",
    "to_thread",
    "run_coroutine_threadsafe",
    "Thread",
    "Process",
    "Timer",
    "start_new_thread",
    "add_task",
    "apply_async",
    "map_async",
    "spawn",
    "spawn_later",
    "start_background_task",
];

/// Callees that keep a function to invoke later. Anything else is assumed to call its
/// argument during the call (`map`, `sorted`, `filter`).
const REGISTRARS: [&str; 44] = [
    "route",
    "add_route",
    "add_api_route",
    "add_url_rule",
    "add_websocket_route",
    "Route",
    "path",
    "re_path",
    "url",
    "get",
    "post",
    "put",
    "patch",
    "delete",
    "head",
    "options",
    "add_get",
    "add_post",
    "add_put",
    "add_patch",
    "add_delete",
    "on",
    "bind",
    "after",
    "signal",
    "subscribe",
    "register",
    "connect",
    "add_listener",
    "add_event_handler",
    "add_exception_handler",
    "add_handler",
    "add_done_callback",
    "add_command",
    "add_job",
    "add_middleware",
    "add_argument",
    "set_defaults",
    "set_handler",
    "call_later",
    "call_soon",
    "call_soon_threadsafe",
    "call_at",
    "property",
];

/// Callees that hand back the function they are given, to be called as it would be.
pub(super) const WRAPPERS: [&str; 4] = ["partial", "partialmethod", "wraps", "sync_to_async"];

/// Builtins that only look at what they are given.
pub(super) const NEVER_CALLS: [&str; 14] = [
    "isinstance",
    "issubclass",
    "callable",
    "print",
    "repr",
    "str",
    "id",
    "hash",
    "len",
    "type",
    "getattr",
    "setattr",
    "hasattr",
    "cast",
];

pub(super) fn is_spawner(name: &str) -> bool {
    SPAWNERS.contains(&name)
}

pub(super) fn handoff_mode(name: &str) -> Mode {
    if is_spawner(name) {
        Mode::Spawn
    } else if REGISTRARS.contains(&name) {
        Mode::Register
    } else {
        Mode::Call
    }
}

/// Some keywords say it whatever the callee: `Button(command=save)`.
pub(super) fn keyword_mode(keyword: Option<&str>, by_default: Mode) -> Mode {
    match keyword {
        Some(name)
            if matches!(
                name,
                "command"
                    | "callback"
                    | "handler"
                    | "listener"
                    | "default_factory"
                    | "view_func"
                    | "endpoint"
                    | "lifespan"
            ) || name.starts_with("on_")
                || name.ends_with("_callback")
                || name.ends_with("_handler") =>
        {
            Mode::Register
        }
        _ => by_default,
    }
}
