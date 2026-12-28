//! End-to-end checks of the Python producer on small projects. Up to the marked line
//! each is the original's test of the same name (`crates/codeviz-rust/tests/producer.rs`)
//! put to equivalent Python.

#![allow(clippy::unwrap_used, reason = "test helpers fail loudly")]

use std::{fs, path::PathBuf};

use codeviz_ir::{Certainty, Document, ExitKind, Mode, Role, Step, Unit, UnitId};
use codeviz_python::{AnalyzeOptions, Checker, Resolver, analyze};

/// A fresh directory with `files` written into it, gone when dropped.
struct Tree(PathBuf);

impl Tree {
    fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let root = std::env::temp_dir().join(format!("codeviz-py-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (path, text) in files {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        Self(root)
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Analyzes `files` as the package `app`, in a directory named for the calling test.
#[track_caller]
fn analyze_files(files: &[(&str, &str)]) -> Document {
    analyze_files_with(files, &AnalyzeOptions::default())
}

#[track_caller]
fn analyze_files_with(files: &[(&str, &str)], options: &AnalyzeOptions) -> Document {
    let at = std::panic::Location::caller();
    let mut files: Vec<(String, &str)> = files
        .iter()
        .map(|(path, text)| (format!("app/{path}"), *text))
        .collect();
    if !files.iter().any(|(path, _)| path == "app/__init__.py") {
        files.push(("app/__init__.py".to_owned(), ""));
    }
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (p.as_str(), *t)).collect();
    let resolver = match &options.resolver {
        Resolver::Syntax => "syntax",
        Resolver::Checker(checker) => checker.name,
    };
    let tree = Tree::new(&format!("{}-{resolver}", at.line()), &files);
    let document = analyze(&tree.0, options).unwrap().document;
    let diagnostics = codeviz_ir::validate(&document);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    document
}

#[track_caller]
fn unit<'d>(document: &'d Document, id: &str) -> &'d Unit {
    document
        .unit(&UnitId::new(format!("python:{id}")))
        .unwrap_or_else(|| panic!("no unit {id} in {:#?}", ids(document)))
}

fn ids(document: &Document) -> Vec<String> {
    document.units.iter().map(|u| u.id.to_string()).collect()
}

/// `(call text, target ids)` for each call site, the ids without `python:`.
fn calls(unit: &Unit) -> Vec<(String, Vec<String>)> {
    unit.calls
        .iter()
        .map(|c| {
            let targets = c.targets.iter();
            (
                c.text.clone(),
                targets
                    .map(|t| t.unit.path().unwrap_or_default().to_owned())
                    .collect(),
            )
        })
        .collect()
}

fn call(text: &str, targets: &[&str]) -> (String, Vec<String>) {
    (
        text.to_owned(),
        targets.iter().map(|t| (*t).to_owned()).collect(),
    )
}

/// Only the calls that reach something.
fn resolved(unit: &Unit) -> Vec<(String, Vec<String>)> {
    let mut calls = calls(unit);
    calls.retain(|(_, targets)| !targets.is_empty());
    calls
}

fn certainties(unit: &Unit) -> Vec<(String, Option<Certainty>)> {
    unit.calls
        .iter()
        .map(|c| (c.text.clone(), c.targets.first().map(|t| t.certainty)))
        .collect()
}

fn entries(document: &Document) -> Vec<(String, String, String)> {
    document
        .entries
        .iter()
        .map(|e| {
            (
                e.label.clone(),
                e.kind.clone(),
                e.unit.path().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

fn entry(label: &str, kind: &str, unit: &str) -> (String, String, String) {
    (label.to_owned(), kind.to_owned(), unit.to_owned())
}

/// Every type checker installed, for tests that need one.
fn checkers() -> Vec<Checker> {
    let here = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let found: Vec<Checker> = codeviz_python::checker_names()
        .filter_map(|name| Checker::find(&here, Some(name)))
        .collect();
    if found.is_empty() {
        eprintln!("skipped: no Python type checker is installed");
    }
    found
}

#[test]
fn resolves_through_modules_imports_and_self() {
    let document = analyze_files(&[
        (
            "main.py",
            "from app import svc\nfrom app.svc import users\nfrom .store import Store as Db\n\
             def main():\n    users.find()\n    Db.open()\n    svc.helper()\n    unknown()\n",
        ),
        ("svc/__init__.py", "def helper(): pass\n"),
        (
            "svc/users.py",
            "from . import helper\ndef find():\n    helper()\n    local()\ndef local(): pass\n",
        ),
        (
            "store.py",
            "class Store:\n    @classmethod\n    def open(cls):\n        return cls._new()\n\
             \x20   @staticmethod\n    def _new():\n        return Store()\n",
        ),
    ]);
    assert_eq!(
        calls(unit(&document, "app.main.main")),
        [
            call("users.find", &["app.svc.users.find"]),
            call("Db.open", &["app.store.Store.open"]),
            call("svc.helper", &["app.svc.helper"]),
            call("unknown", &[]),
        ]
    );
    assert_eq!(
        calls(unit(&document, "app.svc.users.find")),
        [
            call("helper", &["app.svc.helper"]),
            call("local", &["app.svc.users.local"]),
        ]
    );
    assert_eq!(
        calls(unit(&document, "app.store.Store.open")),
        [call("cls._new", &["app.store.Store._new"])]
    );
    let store = unit(&document, "app.store.Store");
    assert_eq!((store.kind.as_str(), store.role), ("class", Role::Group));
    assert_eq!(
        unit(&document, "app.store.Store.open").parent,
        Some(store.id.clone())
    );
}

#[test]
fn methods_of_one_name_get_distinct_ids() {
    // Rust: `fmt` of two trait impls. Python: a property's getter, setter and deleter.
    let document = analyze_files(&[(
        "user.py",
        "class User:\n    @property\n    def name(self): return self._name\n\
         \x20   @name.setter\n    def name(self, value): self._name = value\n\
         \x20   @name.deleter\n    def name(self): del self._name\n",
    )]);
    unit(&document, "app.user.User.name");
    unit(&document, "app.user.User.name.setter");
    unit(&document, "app.user.User.name.deleter");
}

#[test]
fn receivers_resolve_through_declared_types() {
    let document = analyze_files(&[(
        "a.py",
        "from typing import Optional\n\
         class A:\n    inner: Optional['Inner']\n\
         \x20   def run(self, b: 'B', opaque: int):\n        self.step()\n        b.solo()\n\
         \x20       self.inner.work()\n        made = Inner.new()\n        made.work()\n\
         \x20       opaque.solo()\n        unknown.solo()\n\
         \x20   def step(self): pass\n\
         class B:\n    def solo(self): pass\n\
         class Inner:\n    @classmethod\n    def new(cls) -> 'Inner': return cls()\n\
         \x20   def work(self): pass\n",
    )]);
    let exact = Some(Certainty::Exact);
    let expected = [
        ("self.step", exact),
        ("b.solo", exact),
        ("self.inner.work", exact),
        ("Inner.new", exact),
        ("made.work", exact),
        // `int` is known and has no `solo` here: not a guess at `B.solo`.
        ("opaque.solo", None),
        // Nothing known about `unknown`: not a guess at `B.solo` either.
        ("unknown.solo", None),
    ];
    assert_eq!(
        certainties(unit(&document, "app.a.A.run")),
        expected.map(|(text, certainty)| (text.to_owned(), certainty))
    );
}

#[test]
fn methods_on_values_of_unknown_type_are_not_ours_by_name() {
    // `dict.get`, `list.append` and a library's `order` are not the project's.
    let document = analyze_files(&[(
        "lib.py",
        "import sketch\n\
         class Explorer:\n    def get(self): return self.tiles\n\
         class Store:\n    def order(self, id): return id\n\
         class Journey:\n    def append(self): return 0\n\
         def panel(names):\n    sketch.Area('panel').order(1)\n    names.append(1)\n\
         \x20   return sorted(names, key=lambda name: name.get())\n\
         def real(explorer: Explorer, store: Store, journey: Journey):\n    explorer.get()\n\
         \x20   store.order(1)\n    return journey.append()\n",
    )]);
    assert_eq!(
        resolved(unit(&document, "app.lib.panel")),
        [call("{lambda#0}", &["app.lib.panel.{lambda#0}"])],
        "only the lambda handed to `sorted` resolves"
    );
    assert_eq!(
        calls(unit(&document, "app.lib.panel.{lambda#0}")),
        [call("name.get", &[])]
    );
    assert_eq!(
        calls(unit(&document, "app.lib.real")),
        [
            call("explorer.get", &["app.lib.Explorer.get"]),
            call("store.order", &["app.lib.Store.order"]),
            call("journey.append", &["app.lib.Journey.append"]),
        ]
    );
}

#[test]
fn receivers_resolve_through_wrappers_patterns_and_closures() {
    let document = analyze_files(&[(
        "lib.py",
        "from typing import Annotated, Iterable\n\
         class Store:\n    def order(self): pass\n\
         class Track:\n    def span(self): pass\n\
         class Explorer:\n    def track(self) -> Track | None: pass\n    def tile(self): pass\n\
         \x20   def settle(self): pass\n    def tracks(self) -> dict[str, Track]: pass\n\
         async def reorder(store: Annotated[Store, 'state']):\n    store.order()\n\
         def system(explorer: Explorer, moving: Iterable[Explorer]):\n\
         \x20   for one in moving: one.settle()\n    track = explorer.track()\n\
         \x20   if (again := explorer.track()): again.span()\n\
         \x20   for name, each in explorer.tracks().items(): each.span()\n\
         \x20   def near(tile):\n        explorer.tile()\n        track.span()\n\
         \x20   shadowed = lambda explorer: explorer.tile()\n\
         \x20   print(f'{explorer.tile()}')\n",
    )]);
    assert_eq!(
        resolved(unit(&document, "app.lib.reorder")),
        [call("store.order", &["app.lib.Store.order"])]
    );
    assert_eq!(
        resolved(unit(&document, "app.lib.system")),
        [
            call("one.settle", &["app.lib.Explorer.settle"]),
            call("explorer.track", &["app.lib.Explorer.track"]),
            call("explorer.track", &["app.lib.Explorer.track"]),
            call("again.span", &["app.lib.Track.span"]),
            call("explorer.tracks", &["app.lib.Explorer.tracks"]),
            call("each.span", &["app.lib.Track.span"]),
            call("explorer.tile", &["app.lib.Explorer.tile"]),
        ]
    );
    // A nested function sees what it captures, a returned value included.
    assert_eq!(
        resolved(unit(&document, "app.lib.system.near")),
        [
            call("explorer.tile", &["app.lib.Explorer.tile"]),
            call("track.span", &["app.lib.Track.span"]),
        ]
    );
    // A parameter shadows the capture of the same name.
    assert_eq!(resolved(unit(&document, "app.lib.system.{lambda#0}")), []);
}

#[test]
fn control_flow_becomes_steps() {
    let document = analyze_files(&[(
        "lib.py",
        "def check(q: int) -> int:\n    if q == 0:\n        raise ValueError('zero')\n\
         \x20   for _ in range(q):\n        tick()\n    match q:\n        case 1:\n\
         \x20           return one()\n        case _:\n            raise ValueError()\n\
         def tick(): pass\ndef one(): return 1\n",
    )]);
    let body = unit(&document, "app.lib.check").body.clone().unwrap();
    let [
        Step::Branch { arms, .. },
        // `range(q)`, evaluated once.
        Step::Call { .. },
        Step::Loop { .. },
        Step::Branch {
            arms: match_arms, ..
        },
    ] = body.as_slice()
    else {
        panic!("unexpected body {body:#?}");
    };
    let fails = |step: Option<&Step>| {
        matches!(
            step,
            Some(Step::Exit {
                kind: ExitKind::Error,
                ..
            })
        )
    };
    assert!(fails(arms[0].body.last()));
    assert!(
        arms[1].body.is_empty(),
        "missing else is an explicit empty arm"
    );
    assert!(fails(match_arms[1].body.last()));
}

#[test]
fn calls_that_may_raise_propagate() {
    // Rust: `?` and a `Result`'s tail call.
    let document = analyze_files(&[(
        "lib.py",
        "def a():\n    b()\n    c()\n    try:\n        b()\n    except ValueError:\n        pass\n\
         \x20   try:\n        b()\n    except KeyError:\n        pass\n    return d()\n\
         def b(): raise ValueError('b')\ndef c(): pass\ndef d(): return b()\n",
    )]);
    let propagates: Vec<(String, bool)> = unit(&document, "app.lib.a")
        .calls
        .iter()
        .map(|c| (c.text.clone(), c.propagates))
        .collect();
    let expected = [
        ("b", true),
        ("c", false),
        // Caught here, and not by the next.
        ("b", false),
        ("b", true),
        ("d", true),
    ];
    assert_eq!(
        propagates,
        expected.map(|(text, propagates)| (text.to_owned(), propagates))
    );
}

#[test]
fn handoffs_and_routes() {
    let document = analyze_files(&[(
        "main.py",
        "from threading import Thread\nfrom starlette.routing import Route\n\
         def main():\n    app = Starlette(routes=[Route('/health', health)])\n\
         \x20   Thread(target=lambda: work()).start()\n\
         async def health(request): return 'ok'\ndef work(): pass\n\
         if __name__ == '__main__':\n    main()\n",
    )]);
    let handoffs: Vec<(&str, Mode, Vec<String>)> = unit(&document, "app.main.main")
        .calls
        .iter()
        .filter(|c| c.mode != Mode::Call)
        .map(|c| {
            let targets = c.targets.iter().map(|t| t.unit.to_string()).collect();
            (c.text.as_str(), c.mode, targets)
        })
        .collect();
    assert_eq!(
        handoffs,
        [
            (
                "health",
                Mode::Register,
                vec!["python:app.main.health".to_owned()]
            ),
            (
                "{lambda#0}",
                Mode::Spawn,
                vec!["python:app.main.main.{lambda#0}".to_owned()]
            ),
        ]
    );
    assert_eq!(
        calls(unit(&document, "app.main.main.{lambda#0}")),
        [call("work", &["app.main.work"])]
    );
    assert_eq!(
        entries(&document),
        [
            entry("GET /health", "http", "app.main.health"),
            entry("app.main main", "main", "app.main.main"),
        ]
    );
}

#[test]
fn content_hash_ignores_formatting_and_comments() {
    let hash = |source: &str| {
        unit(&analyze_files(&[("lib.py", source)]), "app.lib.f")
            .content_hash
            .clone()
            .unwrap()
    };
    assert_eq!(
        hash("def f(a): g(a,1)\ndef g(): pass\n"),
        hash("# note\ndef f( a ):\n    # call\n    g(a, 1)  # it\n\n\ndef g(): pass\n")
    );
    assert_ne!(
        hash("def f(): g()\ndef g(): pass\n"),
        hash("def f():\n    g()\n    g()\ndef g(): pass\n")
    );
    assert_ne!(
        hash("def f(x):\n    if x:\n        g()\n    g()\n"),
        hash("def f(x):\n    if x:\n        g()\n        g()\n"),
        "indentation is not formatting"
    );
}

#[test]
fn a_variable_passed_along_is_not_a_method_of_the_same_name() {
    let document = analyze_files(&[(
        "main.py",
        "class App:\n    def state(self): return 1\ndef show(state): pass\n\
         def main():\n    state = 2\n    show(state)\n",
    )]);
    assert_eq!(
        calls(unit(&document, "app.main.main")),
        [call("show", &["app.main.show"])]
    );
}

#[test]
fn environments_builds_and_broken_manifests_are_skipped() {
    let tree = Tree::new(
        "skipped",
        &[
            ("app/pyproject.toml", "[project]\nname = 'app'\n"),
            ("app/app/__init__.py", "def f(): pass\n"),
            // Found by the marker every virtual environment has, whatever it is called.
            ("app/python/pyvenv.cfg", ""),
            ("app/python/lib/dep.py", "def f(): pass\n"),
            ("app/build/lib/app/__init__.py", "def f(): pass\n"),
            ("app/.tox/x.py", "def f(): pass\n"),
            ("app/tests/test_app.py", "def f(): pass\n"),
            ("app/app/test_inside.py", "def f(): pass\n"),
            ("broken/pyproject.toml", "[project\nname ="),
            ("broken/broken/__init__.py", "def f(): pass\n"),
        ],
    );
    let analysis = analyze(&tree.0, &AnalyzeOptions::default()).unwrap();
    assert_eq!(
        ids(&analysis.document),
        [
            "python:app",
            "python:app.f",
            "python:broken",
            "python:broken.f"
        ]
    );
    let notes = analysis.notes.join("\n");
    assert!(
        notes.contains("no commands read from pyproject.toml: failed to parse manifest"),
        "{notes}"
    );
    assert!(notes.contains("skipped 2 test files"), "{notes}");

    let options = AnalyzeOptions {
        include_tests: true,
        ..AnalyzeOptions::default()
    };
    let with_tests = analyze(&tree.0, &options).unwrap().document;
    unit(&with_tests, "app.test_inside.f");
    unit(&with_tests, "tests.test_app.f");
}

#[test]
fn every_package_and_program_is_named_as_it_is_imported() {
    let tree = Tree::new(
        "targets",
        &[
            (
                "pyproject.toml",
                "[project]\nname = 'app'\n[project.scripts]\nrg = 'app.core:main'\n",
            ),
            (
                "src/app/core.py",
                "from . import flags\nfrom app import run\ndef main():\n    flags.parse()\n    run()\n",
            ),
            ("src/app/flags.py", "def parse(): pass\n"),
            (
                "src/app/__init__.py",
                "from app import store\ndef run(): store.open()\n",
            ),
            ("src/app/store.py", "def open(): pass\n"),
            ("src/app/__main__.py", "from app import run\nrun()\n"),
            (
                "scripts/extra.py",
                "import app.store\nimport beside\n\
                 if __name__ == '__main__':\n    app.store.open()\n    beside.go()\n",
            ),
            ("scripts/beside.py", "def go(): pass\n"),
        ],
    );
    let analysis = analyze(&tree.0, &AnalyzeOptions::default()).unwrap();
    let document = &analysis.document;
    assert_eq!(codeviz_ir::validate(document), Vec::new());
    assert_eq!(
        calls(unit(document, "app.core.main")),
        [
            call("flags.parse", &["app.flags.parse"]),
            call("run", &["app.run"]),
        ]
    );
    // A script sees the files beside it.
    assert_eq!(
        calls(unit(document, "scripts.extra.<module>")),
        [
            call("app.store.open", &["app.store.open"]),
            call("beside.go", &["scripts.beside.go"]),
        ]
    );
    assert_eq!(
        entries(document),
        [
            entry("rg main", "main", "app.core.main"),
            entry("app.__main__ main", "main", "app.run"),
            entry("scripts.extra main", "main", "scripts.extra.<module>"),
        ]
    );
}

#[test]
fn a_directory_inside_a_package_is_that_part_of_it() {
    let tree = Tree::new(
        "inside",
        &[
            ("pyproject.toml", "[project]\nname = 'app'\n"),
            ("app/__init__.py", "def top(): pass\n"),
            (
                "app/svc/__init__.py",
                "from app import top\ndef helper(): top()\n",
            ),
            (
                "app/svc/users.py",
                "from app import svc\ndef find(): svc.helper()\n",
            ),
        ],
    );
    let analysis = analyze(&tree.0.join("app/svc"), &AnalyzeOptions::default()).unwrap();
    let document = &analysis.document;
    assert_eq!(
        calls(unit(document, "app.svc.users.find")),
        [call("svc.helper", &["app.svc.helper"])]
    );
    assert!(document.unit(&UnitId::new("python:app.top")).is_none());
    let find = unit(document, "app.svc.users.find");
    assert_eq!(find.location.as_ref().unwrap().uri, "users.py");
    assert_eq!(
        analysis.notes[1],
        "analyzing only app/svc of the project around it"
    );
}

#[test]
fn a_type_checker_resolves_what_names_alone_cannot() {
    let source = "import json\n\
        class Shape:\n    def area(self) -> float: raise NotImplementedError\n\
        \x20   def describe(self) -> str: return str(self.area())\n\
        class Circle(Shape):\n    def area(self) -> float: return 3.0\n\
        class Square(Shape):\n    def area(self) -> float: return 1.0\n\
        class Store:\n    def copy(self) -> list[int]: return []\n\
        def make(): return Circle()\n\
        def circle():\n    c = make()\n    return c.area()\n\
        def doubled(store: Store):\n    return store.copy().copy()\n\
        def report(area) -> float: return area()\n\
        def ends(shapes: list[Circle]):\n    return max(shapes, key=id).area()\n";
    for checker in checkers() {
        let name = checker.name;
        let options = AnalyzeOptions {
            resolver: Resolver::Checker(checker),
            ..AnalyzeOptions::default()
        };
        let document = analyze_files_with(&[("lib.py", source)], &options);
        assert_eq!(
            calls(unit(&document, "app.lib.doubled")),
            [
                call("store.copy", &["app.lib.Store.copy"]),
                call(".copy", &[]),
            ],
            "{name}: list.copy is not Store.copy"
        );
        assert_eq!(
            calls(unit(&document, "app.lib.circle"))[1],
            call("c.area", &["app.lib.Circle.area"]),
            "{name}: what `make` returns picks the implementation"
        );
        assert!(
            calls(unit(&document, "app.lib.Shape.describe")).contains(&call(
                "self.area",
                &["app.lib.Circle.area", "app.lib.Square.area"]
            )),
            "{name}: on any `Shape`, any implementation may run"
        );
        assert_eq!(
            calls(unit(&document, "app.lib.report")),
            [call("area", &[])],
            "{name}: a parameter is not a function of the same name"
        );
        // Only a type checker knows what `max` gives back.
        let last = unit(&document, "app.lib.ends").calls.last().unwrap();
        assert_eq!(last.targets[0].unit.as_str(), "python:app.lib.Circle.area");
        assert_eq!(last.targets[0].certainty, Certainty::Exact);
    }
}

#[test]
fn a_type_checker_runs_in_each_project_and_says_what_it_did() {
    let shapes = "class Circle:\n    def area(self): return 1\n\
        def total():\n    return max([Circle()], key=id).area()\n";
    let Some(checker) = checkers().into_iter().next() else {
        return;
    };
    let name = checker.name;
    let tree = Tree::new(
        "projects",
        &[
            ("app/pyproject.toml", "[project]\nname = 'app'\n"),
            ("app/app.py", shapes),
            ("examples/demo/pyproject.toml", "[project]\nname = 'demo'\n"),
            ("examples/demo/demo.py", shapes),
        ],
    );
    let options = AnalyzeOptions {
        resolver: Resolver::Checker(checker),
        ..AnalyzeOptions::default()
    };
    let analysis = analyze(&tree.0, &options).unwrap();
    for module in ["app", "demo"] {
        assert_eq!(
            calls(unit(&analysis.document, &format!("{module}.total"))).last(),
            Some(&call(".area", &[&format!("{module}.Circle.area")])),
        );
    }
    let notes = analysis.notes.join("\n");
    assert!(notes.contains(&format!("{name} looked up ")), "{notes}");
    assert!(notes.contains(" in 2 projects"), "{notes}");
}

#[test]
fn functions_registered_with_a_framework_are_handoffs() {
    // Rust: Bevy's `add_systems`. Python: signals, schedulers, callbacks by keyword.
    let document = analyze_files(&[(
        "lib.py",
        "import atexit, signal\n\
         def plugin(app, scheduler, button):\n    atexit.register(close)\n\
         \x20   signal.signal(signal.SIGTERM, stop)\n\
         \x20   scheduler.add_job(tick, 'interval')\n    button.clicked.connect(pressed)\n\
         \x20   app.add_event_handler('startup', start)\n    app.run(on_error=failed)\n\
         def close(): pass\ndef stop(a, b): pass\ndef tick(): pass\ndef pressed(): pass\n\
         def start(): pass\ndef failed(): pass\n",
    )]);
    let passed: Vec<(String, Mode)> = unit(&document, "app.lib.plugin")
        .calls
        .iter()
        .filter(|c| !c.targets.is_empty())
        .map(|c| (c.text.clone(), c.mode))
        .collect();
    assert_eq!(
        passed,
        ["close", "stop", "tick", "pressed", "start", "failed"]
            .map(|name| (name.to_owned(), Mode::Register))
    );
}

#[test]
fn re_exported_paths_resolve_exactly() {
    let document = analyze_files(&[
        (
            "__init__.py",
            "from .value import *\nfrom .shapes import Circle as Round\n\
             def make():\n    Value.int()\n    Round.new()\n",
        ),
        (
            "user.py",
            "from app import Value, Round\ndef go():\n    Value.int()\n    Round.new()\n",
        ),
        (
            "value.py",
            "class Value:\n    @staticmethod\n    def int(): pass\n",
        ),
        (
            "shapes.py",
            "class Circle:\n    @classmethod\n    def new(cls): pass\n",
        ),
    ]);
    for caller in ["app.make", "app.user.go"] {
        let unit = unit(&document, caller);
        assert_eq!(
            calls(unit),
            [
                call("Value.int", &["app.value.Value.int"]),
                call("Round.new", &["app.shapes.Circle.new"]),
            ],
            "{caller}"
        );
        assert!(
            certainties(unit)
                .iter()
                .all(|(_, c)| *c == Some(Certainty::Exact)),
            "{caller}"
        );
    }
}

#[test]
fn re_exports_resolve_through_another_packages_prelude() {
    let tree = Tree::new(
        "prelude",
        &[
            ("proto/pyproject.toml", "[project]\nname = 'proto'\n"),
            (
                "proto/proto/__init__.py",
                "from .one_of import *\nfrom .ty import *\n",
            ),
            (
                "proto/proto/ty.py",
                "class Type:\n    @staticmethod\n    def table(): pass\n",
            ),
            // Another `Type`, which the later import replaces.
            ("proto/proto/one_of.py", "class Kind: pass\n"),
            ("engine/pyproject.toml", "[project]\nname = 'engine'\n"),
            ("engine/engine/__init__.py", ""),
            (
                "engine/engine/prelude.py",
                "from proto import Type as Type\n",
            ),
            ("cli/pyproject.toml", "[project]\nname = 'cli'\n"),
            ("cli/cli/__init__.py", ""),
            (
                "cli/cli/commands.py",
                "from engine.prelude import *\ndef f(): Type.table()\n",
            ),
        ],
    );
    let analysis = analyze(&tree.0, &AnalyzeOptions::default()).unwrap();
    let f = unit(&analysis.document, "cli.commands.f");
    assert_eq!(calls(f), [call("Type.table", &["proto.ty.Type.table"])]);
    assert_eq!(certainties(f)[0].1, Some(Certainty::Exact));
}

#[test]
fn every_callee_shape_keeps_its_calls() {
    let source = "class Wrap:\n    @staticmethod\n    def make(): return 1\n\
        class Store:\n    def __init__(self, f): self.f = f\n\
        \x20   def get(self): return self\n    def sum(self): return 2\n\
        def a(x): return x\ndef pick(kind): return one\ndef one(): return 1\n\
        def two(): return 2\n\
        def p(xs: list[int], s: Store):\n    v = list(map(lambda x: a(x), xs))\n\
        \x20   pick(int)()\n    (two)()\n    s.get().f()\n    Wrap.make()\n\
        \x20   s.get().sum()\n    '{}'.format(one()).strip()\n    [f() for f in (two,)]\n\
        \x20   return v\n";
    let mut resolvers = vec![Resolver::Syntax];
    resolvers.extend(checkers().into_iter().map(Resolver::Checker));
    for resolver in resolvers {
        let options = AnalyzeOptions {
            resolver: resolver.clone(),
            ..AnalyzeOptions::default()
        };
        let document = analyze_files_with(&[("lib.py", source)], &options);
        assert_eq!(
            calls(unit(&document, "app.lib.p")),
            [
                call("map", &[]),
                call("{lambda#0}", &["app.lib.p.{lambda#0}"]),
                call("list", &[]),
                call("pick", &["app.lib.pick"]),
                call("pick(int)", &["app.lib.one"]),
                call("two", &["app.lib.two"]),
                call("s.get", &["app.lib.Store.get"]),
                // A field called is no method of ours.
                call(".f", &[]),
                call("Wrap.make", &["app.lib.Wrap.make"]),
                call("s.get", &["app.lib.Store.get"]),
                call(".sum", &["app.lib.Store.sum"]),
                call("one", &["app.lib.one"]),
                call(".format", &[]),
                call(".strip", &[]),
                call("f", &["app.lib.two"]),
            ],
            "{resolver:?}"
        );
        assert_eq!(
            calls(unit(&document, "app.lib.p.{lambda#0}")),
            [call("a", &["app.lib.a"])],
            "{resolver:?}"
        );
    }
}

#[test]
fn a_function_defined_per_condition_says_its_condition() {
    let document = analyze_files(&[(
        "lib.py",
        "import sys\nif sys.platform == 'win32':\n    def open(): pass\nelse:\n    def open(): pass\n\
         try:\n    from fast import dumps\nexcept ImportError:\n    def dumps(): pass\n\
         class File:\n    if sys.version_info >= (3, 12):\n        def open(self): pass\n\
         \x20   else:\n        def open(self): pass\n\
         def f(file: File):\n    open()\n    dumps()\n    file.open()\n",
    )]);
    let cfg = |id: &str| {
        let attributes = &unit(&document, id).attributes;
        attributes.get("cfg").map(ToString::to_string)
    };
    assert_eq!(
        cfg("app.lib.open").as_deref(),
        Some("sys.platform == 'win32'")
    );
    assert_eq!(
        cfg("app.lib.open{variant#1}").as_deref(),
        Some("not(sys.platform == 'win32')")
    );
    assert_eq!(cfg("app.lib.dumps").as_deref(), Some("except ImportError"));
    assert_eq!(
        cfg("app.lib.File.open{variant#1}").as_deref(),
        Some("not(sys.version_info >= (3, 12))")
    );
    // Either may be the one that is there.
    assert_eq!(
        calls(unit(&document, "app.lib.f")),
        [
            call("open", &["app.lib.open", "app.lib.open{variant#1}"]),
            call("dumps", &["app.lib.dumps"]),
            call(
                "file.open",
                &["app.lib.File.open", "app.lib.File.open{variant#1}"]
            ),
        ]
    );
}

// ---- From here on, what only Python has. ----

#[test]
fn properties_run_where_they_are_read_and_set() {
    let document = analyze_files(&[(
        "lib.py",
        "class Text:\n    @property\n    def plain(self): return self._plain\n\
         \x20   @plain.setter\n    def plain(self, new): self.changed()\n\
         \x20   def changed(self): pass\n    def width(self): return 1\n\
         def f(text: Text):\n    show(text.plain)\n    text.plain = 1\n    text.other = 2\n\
         \x20   text.width\n\
         def show(plain): pass\n",
    )]);
    assert_eq!(
        calls(unit(&document, "app.lib.f")),
        [
            call("text.plain", &["app.lib.Text.plain"]),
            call("show", &["app.lib.show"]),
            call("text.plain", &["app.lib.Text.plain.setter"]),
        ]
    );
    for checker in checkers() {
        // Told that `plain` is defined twice, or once: the same.
        let options = AnalyzeOptions {
            resolver: Resolver::Checker(checker.clone()),
            ..AnalyzeOptions::default()
        };
        let source = "class Text:\n    @property\n    def plain(self): return 1\n\
             \x20   @plain.setter\n    def plain(self, new): pass\n\
             def f(texts: list[Text]):\n    print(max(texts, key=id).plain)\n\
             \x20   max(texts, key=id).plain = 1\n";
        let document = analyze_files_with(&[("lib.py", source)], &options);
        assert_eq!(
            resolved(unit(&document, "app.lib.f")),
            [
                call(".plain", &["app.lib.Text.plain"]),
                call(".plain", &["app.lib.Text.plain.setter"]),
            ],
            "{}",
            checker.name
        );
    }
}

/// A body in one line: calls by the last part of what they reach, `!` for an exit.
fn outline(unit: &Unit, steps: &[Step]) -> String {
    let parts = steps.iter().filter_map(|step| match step {
        Step::Call { call } => {
            let call = unit.calls.iter().find(|c| c.key == *call)?;
            let target = call.targets.first()?.unit.to_string();
            let name = target.rsplit('.').next().unwrap_or_default().to_owned();
            Some(if call.propagates { name + "?" } else { name })
        }
        Step::Branch { guard, arms } => {
            let arms = arms
                .iter()
                .map(|arm| format!("{}: {}", arm.label, outline(unit, &arm.body)));
            let arms = arms.collect::<Vec<_>>().join(" | ");
            Some(format!("{}({arms})", guard.as_deref().unwrap_or_default()))
        }
        Step::Loop { body, .. } => Some(format!("[{}]", outline(unit, body))),
        Step::Exit { kind, .. } => Some(format!("!{kind:?}")),
        _ => Some("?".to_owned()),
    });
    parts.collect::<Vec<_>>().join(" ")
}

#[track_caller]
fn body(document: &Document, id: &str) -> String {
    let unit = unit(document, id);
    outline(unit, unit.body.as_deref().unwrap_or_default())
}

#[test]
fn fastapi_routes_carry_the_prefixes_they_are_included_under() {
    let document = analyze_files(&[
        (
            "main.py",
            "from fastapi import FastAPI\nfrom .api import users\nfrom .api.admin import router as admin\n\
             app = FastAPI()\napp.include_router(users.router, prefix='/v1')\n\
             app.include_router(admin)\n\
             @app.get('/health')\nasync def health(): pass\n\
             @app.websocket('/live')\nasync def live(socket): pass\n",
        ),
        ("api/__init__.py", ""),
        (
            "api/users.py",
            "from fastapi import APIRouter\nrouter = APIRouter(prefix='/users')\n\
             @router.get('/{id}')\nasync def show(id: int): pass\n\
             @router.post('')\nasync def create(): pass\n",
        ),
        (
            "api/admin.py",
            "from fastapi import APIRouter\nrouter = APIRouter()\n\
             @router.delete('/purge')\ndef purge(): pass\n",
        ),
    ]);
    assert_eq!(
        entries(&document),
        [
            entry("DELETE /purge", "http", "app.api.admin.purge"),
            entry("POST /v1/users", "http", "app.api.users.create"),
            entry("GET /v1/users/{id}", "http", "app.api.users.show"),
            entry("GET /health", "http", "app.main.health"),
            entry("WEBSOCKET /live", "http", "app.main.live"),
        ]
    );
}

#[test]
fn flask_blueprints_and_class_based_views_are_routes() {
    let document = analyze_files(&[(
        "web.py",
        "from flask import Flask, Blueprint\nfrom flask.views import MethodView\n\
         app = Flask(__name__)\nshop = Blueprint('shop', __name__, url_prefix='/shop')\n\
         @app.route('/')\ndef home(): pass\n\
         @shop.route('/cart', methods=['GET', 'POST'])\ndef cart(): pass\n\
         class Items(MethodView):\n    def get(self, id): pass\n    def delete(self, id): pass\n\
         \x20   def helper(self): pass\n\
         shop.add_url_rule('/items/<int:id>', view_func=Items.as_view('items'))\n\
         app.register_blueprint(shop)\n",
    )]);
    let mut found = entries(&document);
    found.sort();
    assert_eq!(
        found,
        [
            entry(
                "DELETE /shop/items/<int:id>",
                "http",
                "app.web.Items.delete"
            ),
            entry("GET /", "http", "app.web.home"),
            entry("GET /shop/cart", "http", "app.web.cart"),
            entry("GET /shop/items/<int:id>", "http", "app.web.Items.get"),
            entry("POST /shop/cart", "http", "app.web.cart"),
        ]
    );
}

#[test]
fn django_url_patterns_are_routes_under_what_includes_them() {
    let document = analyze_files(&[
        (
            "urls.py",
            "from django.urls import include, path\nfrom . import views\n\
             urlpatterns = [\n    path('', views.home),\n    path('blog/', include('app.blog.urls')),\n]\n",
        ),
        ("views.py", "def home(request): pass\n"),
        ("blog/__init__.py", ""),
        (
            "blog/urls.py",
            "from django.urls import path\nfrom .views import Post, archive\n\
             urlpatterns = [path('<int:pk>/', Post.as_view()), path('archive/', archive)]\n",
        ),
        (
            "blog/views.py",
            "from django.views import View\n\
             class Post(View):\n    def get(self, request, pk): pass\n    def post(self, request, pk): pass\n\
             def archive(request): pass\n",
        ),
    ]);
    let mut found = entries(&document);
    found.sort();
    let units = found
        .iter()
        .map(|(label, _, unit)| (label.as_str(), unit.as_str()));
    let units: Vec<_> = units.collect();
    assert_eq!(
        units,
        [
            ("ANY /", "app.views.home"),
            ("ANY /blog/archive/", "app.blog.views.archive"),
            ("GET /blog/<int:pk>/", "app.blog.views.Post.get"),
            ("POST /blog/<int:pk>/", "app.blog.views.Post.post"),
        ]
    );
}

#[test]
fn commands_and_tasks_are_entries() {
    let document = analyze_files(&[(
        "jobs.py",
        "import click\nfrom celery import Celery, shared_task\nqueue = Celery('jobs')\n\
         @click.group()\ndef cli(): pass\n\
         @cli.command()\n@click.option('--all')\ndef sync(all): send.delay(1)\n\
         @queue.task\ndef send(id): pass\n\
         @shared_task(bind=True)\ndef clean(self): pass\n",
    )]);
    let found = entries(&document);
    let of = |kind: &str| -> Vec<&str> {
        let of_kind = found.iter().filter(|(_, k, _)| k == kind);
        of_kind.map(|(_, _, unit)| unit.as_str()).collect()
    };
    assert_eq!(of("consumer"), ["app.jobs.clean", "app.jobs.send"]);
    assert!(of("cli").contains(&"app.jobs.sync"), "{found:?}");
    // `send.delay(..)` hands the task off to a worker.
    let sync = unit(&document, "app.jobs.sync");
    let sent = sync.calls.iter().find(|c| !c.targets.is_empty()).unwrap();
    assert_eq!(sent.mode, Mode::Spawn);
    assert_eq!(sent.targets[0].unit, UnitId::new("python:app.jobs.send"));
}

#[test]
fn exceptions_go_as_far_as_the_handler_that_takes_them() {
    let document = analyze_files(&[(
        "lib.py",
        "class Lost(LookupError): pass\n\
         def find(id):\n    if not id:\n        raise Lost(id)\n    return id\n\
         def bare(id): find(id)\n\
         def handled(id):\n    try:\n        find(id)\n    except KeyError: a()\n    except LookupError: b()\n\
         def wrong(id):\n    try:\n        find(id)\n    except ValueError: a()\n    finally: c()\n\
         def again(id):\n    try:\n        find(id)\n    except Lost:\n        b()\n        raise\n\
         def hushed(id):\n    with suppress(LookupError):\n        find(id)\n\
         def a(): pass\ndef b(): pass\ndef c(): pass\n\
         from contextlib import suppress\n",
    )]);
    let fails = |id: &str| body(&document, &format!("app.lib.{id}"));
    assert_eq!(fails("bare"), "find?");
    // Caught here, so it goes no further.
    assert!(!fails("handled").contains('?'), "{}", fails("handled"));
    assert!(
        fails("handled").contains("except LookupError: b"),
        "{}",
        fails("handled")
    );
    // Not what this one catches; `finally` runs either way.
    assert!(fails("wrong").contains("find?"), "{}", fails("wrong"));
    assert!(fails("wrong").ends_with('c'), "{}", fails("wrong"));
    assert!(fails("again").contains("b !Error"), "{}", fails("again"));
    assert!(!fails("hushed").contains('?'), "{}", fails("hushed"));
}

#[test]
fn with_enters_and_exits() {
    let document = analyze_files(&[(
        "lib.py",
        "from contextlib import contextmanager\n\
         class Lock:\n    def __enter__(self): return self\n    def __exit__(self, *why): pass\n\
         \x20   def held(self): pass\n\
         @contextmanager\ndef opened():\n    before()\n    yield Lock()\n    after()\n\
         def f():\n    with Lock() as lock:\n        lock.held()\n    with opened() as lock:\n\
         \x20       lock.held()\n    for row in rows:\n        before()\n\
         def before(): pass\ndef after(): pass\n",
    )]);
    assert_eq!(
        body(&document, "app.lib.f"),
        "__enter__ held __exit__ opened held [before]"
    );
    assert_eq!(body(&document, "app.lib.opened"), "before after");
}

#[test]
fn methods_are_found_in_the_order_python_looks() {
    let document = analyze_files(&[
        (
            "base.py",
            "class Base:\n    def run(self): self.step()\n    def step(self): pass\n    def done(self): pass\n",
        ),
        (
            "lib.py",
            "from .base import Base\n\
             class Logs:\n    def done(self): pass\n\
             class Job(Logs, Base):\n    def __init__(self): self.reset()\n    def reset(self): pass\n\
             \x20   def step(self): super().step()\n\
             def f():\n    job = Job()\n    job.run()\n    job.done()\n    Job.reset(job)\n",
        ),
    ]);
    assert_eq!(
        calls(unit(&document, "app.lib.f")),
        [
            call("Job", &["app.lib.Job.__init__"]),
            call("job.run", &["app.base.Base.run"]),
            call("job.done", &["app.lib.Logs.done"]),
            call("Job.reset", &["app.lib.Job.reset"]),
        ]
    );
    // `self` may be the subclass, whose `step` then runs.
    assert_eq!(
        resolved(unit(&document, "app.base.Base.run")),
        [call(
            "self.step",
            &["app.base.Base.step", "app.lib.Job.step"]
        )]
    );
    assert_eq!(
        resolved(unit(&document, "app.lib.Job.step")),
        [call(".step", &["app.base.Base.step"])]
    );
}

#[test]
fn an_entry_says_what_its_decorators_wrap_round_it() {
    let document = analyze_files(&[(
        "web.py",
        "from functools import wraps\nfrom flask import Flask\napp = Flask(__name__)\n\
         def logged(view):\n    @wraps(view)\n    def inner(*args):\n        note()\n        return view(*args)\n    return inner\n\
         def needs(role):\n    def decorate(view):\n        @wraps(view)\n        def check(*args):\n            return view(*args)\n        return check\n    return decorate\n\
         def note(): pass\n\
         @app.get('/')\n@needs('admin')\n@logged\ndef home(): pass\n\
         def f(): home()\n",
    )]);
    let home = &document.entries[0];
    let chain: Vec<_> = home.chain.iter().map(ToString::to_string).collect();
    assert_eq!(home.unit, UnitId::new("python:app.web.home"));
    assert_eq!(
        chain,
        [
            "python:app.web.needs.decorate.check",
            "python:app.web.logged.inner"
        ]
    );
    // The wrapper calls what it wraps.
    assert_eq!(
        resolved(unit(&document, "app.web.logged.inner")),
        [
            call("note", &["app.web.note"]),
            call("view", &["app.web.home"])
        ]
    );
}

#[test]
fn a_parameter_with_no_annotation_is_guessed_from_its_callers() {
    let document = analyze_files(&[(
        "lib.py",
        "class Disk:\n    def save(self): pass\n\
         def store(target): target.save()\n\
         def f(): store(Disk())\n",
    )]);
    let store = unit(&document, "app.lib.store");
    assert_eq!(calls(store), [call("target.save", &["app.lib.Disk.save"])]);
    assert_eq!(
        certainties(store),
        [("target.save".to_owned(), Some(Certainty::Inferred))]
    );
}

#[test]
fn syntax_of_the_newest_python_is_read() {
    let document = analyze_files(&[
        (
            "lib.py",
            "lazy from .other import far\n\
         type Pair[T] = tuple[T, T]\n\
         def first[T](pair: Pair[T]) -> T: return pair[0]\n\
         async def f(items):\n    text = t'{near()} and {items!r}'\n    far()\n\
         \x20   match items:\n        case [one, *_] if near(): far()\n        case {'k': v}: near()\n\
         \x20   if (n := near()): far()\n    return [await g(i) async for i in items]\n\
         async def g(i): pass\ndef near(): pass\n",
        ),
        ("other.py", "def far(): pass\n"),
    ]);
    let run = body(&document, "app.lib.f");
    assert!(run.starts_with("near far "), "{run}");
    assert!(run.ends_with("[g]"), "{run}");
    unit(&document, "app.lib.first");
}

#[test]
fn starlette_and_aiohttp_routes_and_other_commands_are_entries() {
    let document = analyze_files(&[
        (
            "star.py",
            "from starlette.applications import Starlette\nfrom starlette.routing import Mount, Route\n\
             async def index(request): pass\nasync def item(request): pass\n\
             app = Starlette(routes=[Route('/', index), Mount('/shop', routes=[Route('/item', item, methods=['POST'])])])\n",
        ),
        (
            "aio.py",
            "from aiohttp import web\nroutes = web.RouteTableDef()\n\
             @routes.get('/seen')\nasync def seen(request): pass\n\
             async def added(request): pass\n\
             def make():\n    app = web.Application()\n    app.router.add_post('/added', added)\n\
             \x20   app.add_routes(routes)\n    return app\n",
        ),
        (
            "jobs.py",
            "import typer, dramatiq\ncli = typer.Typer()\n\
             @cli.command()\ndef sync(): pass\n\
             @dramatiq.actor\ndef clean(): pass\n",
        ),
    ]);
    let mut found: Vec<_> = entries(&document)
        .into_iter()
        .map(|(label, _, unit)| (label, unit))
        .collect();
    found.sort();
    let found: Vec<_> = found
        .iter()
        .map(|(l, u)| (l.as_str(), u.as_str()))
        .collect();
    assert_eq!(
        found,
        [
            ("GET /", "app.star.index"),
            ("GET /seen", "app.aio.seen"),
            ("POST /added", "app.aio.added"),
            ("POST /shop/item", "app.star.item"),
            ("cli sync", "app.jobs.sync"),
            ("task clean", "app.jobs.clean"),
        ]
    );
}

#[test]
fn asserting_and_leaving_the_program_end_a_function() {
    let document = analyze_files(&[(
        "lib.py",
        "import sys\n\
         def check(n):\n    assert n > 0, 'positive'\n    done()\n\
         def leave():\n    sys.exit('no')\n\
         def done(): pass\n",
    )]);
    let kinds = |id: &str| body(&document, id);
    assert!(
        kinds("app.lib.check").contains('!'),
        "{}",
        kinds("app.lib.check")
    );
    assert!(
        kinds("app.lib.check").ends_with("done"),
        "{}",
        kinds("app.lib.check")
    );
    assert!(
        kinds("app.lib.leave").contains('!'),
        "{}",
        kinds("app.lib.leave")
    );
}
