//! Analyzing a Python project into an IR document, saying on stderr what it is doing.

use std::{
    io::IsTerminal as _,
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};

use anyhow::bail;
use codeviz_ir::{Document, Role};
use codeviz_python::{AnalyzeOptions, Checker, Resolver};

/// How to get a type checker, for whoever has none.
const INSTALL: &str = "`uv tool install basedpyright` or `pip install basedpyright`";

/// How calls are resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Resolve {
    /// the best type checker installed, in the order below; the syntax otherwise.
    Auto,
    /// basedpyright, which also infers what unannotated functions return.
    Basedpyright,
    /// pyright, which does the same.
    Pyright,
    /// ty: faster, but knows less where there are no annotations.
    Ty,
    /// pyrefly: likewise.
    Pyrefly,
    /// the syntax alone: fast, but method calls on values of unknown type are left
    /// unresolved.
    Syntax,
}

impl Resolve {
    /// The type checker asked for by name.
    fn named(self) -> Option<&'static str> {
        match self {
            Self::Auto | Self::Syntax => None,
            Self::Basedpyright => Some("basedpyright"),
            Self::Pyright => Some("pyright"),
            Self::Ty => Some("ty"),
            Self::Pyrefly => Some("pyrefly"),
        }
    }
}

/// How a Python project is analyzed.
#[derive(Debug, clap::Args)]
pub(crate) struct Source {
    /// Include test files (`tests/`, `test_*.py`, `*_test.py`, `conftest.py`).
    #[arg(long)]
    include_tests: bool,
    /// How calls are resolved.
    #[arg(long, value_enum, default_value_t = Resolve::Auto)]
    resolve: Resolve,
}

#[derive(Debug, clap::Args)]
pub(crate) struct AnalyzeArgs {
    /// The Python project to analyze: any directory with Python files under it.
    #[arg(default_value = ".")]
    path: PathBuf,
    /// Write the document here instead of stdout.
    #[arg(short, long)]
    output: Option<PathBuf>,
    #[command(flatten)]
    source: Source,
}

pub(crate) fn run(args: &AnalyzeArgs) -> anyhow::Result<()> {
    let document = analyze(&args.path, &args.source)?;
    crate::ir::write(&document, args.output.as_ref())
}

/// Analyzes the Python project at `path`, with a type checker when asked for or
/// available, saying on stderr what it found and how long each part took.
pub(crate) fn analyze(path: &Path, source: &Source) -> anyhow::Result<Document> {
    let Ok(root) = path.canonicalize() else {
        bail!("no such directory: {}", path.display());
    };
    let root = plain(root);
    let start = Instant::now();
    say(&format!("analyzing {}", root.display()));
    let syntax = AnalyzeOptions {
        include_tests: source.include_tests,
        resolver: Resolver::Syntax,
    };
    let parsed = match codeviz_python::analyze(&root, &syntax) {
        Ok(analysis) => analysis,
        Err(codeviz_python::Error::NoFiles(_)) => bail!(
            "no Python files under {}: point codeviz-py at a Python project{}",
            root.display(),
            if source.include_tests {
                ""
            } else {
                " (tests are left out without --include-tests)"
            }
        ),
        Err(error) => return Err(error.into()),
    };
    let (summary, notes) = parsed.notes.split_first().unzip();
    say(&format!(
        "found {}, {} ({:.1} s)",
        summary.map_or("", String::as_str),
        plural(functions(&parsed.document), "function"),
        start.elapsed().as_secs_f64(),
    ));
    notes.into_iter().flatten().for_each(|note| say(note));

    let checker = match source.resolve {
        Resolve::Syntax => None,
        resolve => Checker::find(&root, resolve.named()),
    };
    let document = match (source.resolve, checker) {
        (Resolve::Syntax, _) => parsed.document,
        (Resolve::Auto, None) => {
            say(&format!(
                "no type checker found: resolving calls from the syntax alone, which misses \
                 method calls on values of unknown type. For exact calls: {INSTALL}"
            ));
            parsed.document
        }
        (resolve, None) => bail!(
            "{} not found on PATH or in the project's virtual environment: install it \
             ({INSTALL}), or pass --resolve syntax",
            resolve.named().unwrap_or_default()
        ),
        (resolve, Some(checker)) => {
            match checked(&root, source.include_tests, checker, &parsed.notes) {
                Ok(document) => document,
                Err(error) if resolve == Resolve::Auto => {
                    let error = anyhow::Error::new(error);
                    say(&format!(
                        "the type checker failed, so calls are resolved from the syntax \
                         alone (pass --resolve syntax to skip it):\n{error:#}"
                    ));
                    parsed.document
                }
                Err(error) => {
                    return Err(anyhow::Error::new(error).context(
                        "the type checker failed; pass --resolve syntax to resolve calls \
                         from the syntax alone",
                    ));
                }
            }
        }
    };
    let (calls, resolved) = calls(&document);
    say(&format!(
        "{} of {} reach the project's own functions, {} ({:.1} s in all)",
        resolved,
        plural(calls, "call"),
        plural(document.entries.len(), "entry"),
        start.elapsed().as_secs_f64(),
    ));
    Ok(document)
}

/// Runs the analysis again with `checker` resolving calls, saying how long it takes
/// while it runs.
fn checked(
    root: &Path,
    include_tests: bool,
    checker: Checker,
    said: &[String],
) -> Result<Document, codeviz_python::Error> {
    let name = checker.name;
    say(&format!(
        "{name}: type-checking the project to resolve calls"
    ));
    let options = AnalyzeOptions {
        include_tests,
        resolver: Resolver::Checker(checker),
    };
    let analysis = ticking(&format!("{name}: running"), || {
        codeviz_python::analyze(root, &options)
    })?;
    for note in analysis.notes.iter().filter(|n| !said.contains(n)) {
        say(note);
    }
    Ok(analysis.document)
}

/// `path` without the `\\?\` Windows puts before a canonical path, which neither a
/// person nor a type checker expects. A path only that prefix can name keeps it.
fn plain(path: PathBuf) -> PathBuf {
    let Some(plain) = path.to_str().and_then(|p| p.strip_prefix(r"\\?\")) else {
        return path;
    };
    let on_a_drive = plain.as_bytes().get(1) == Some(&b':');
    if on_a_drive && Path::new(plain).exists() {
        PathBuf::from(plain)
    } else {
        path
    }
}

/// Runs `work`, showing `label` and the seconds it has taken on stderr: every second
/// on one line rewritten in a terminal, every 30 seconds otherwise.
fn ticking<T>(label: &str, work: impl FnOnce() -> T) -> T {
    let terminal = std::io::stderr().is_terminal();
    let every = Duration::from_secs(if terminal { 1 } else { 30 });
    let start = Instant::now();
    let (done, stop) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            while stop.recv_timeout(every) == Err(mpsc::RecvTimeoutError::Timeout) {
                let seconds = start.elapsed().as_secs();
                if terminal {
                    eprint!("\r  {label} {seconds} s");
                } else {
                    eprintln!("  {label} {seconds} s");
                }
            }
            if terminal {
                eprint!("\r\x1b[K");
            }
        });
        let result = work();
        drop(done);
        result
    })
}

fn say(line: &str) {
    eprintln!("{line}");
}

/// The functions in `document`: every unit that runs.
fn functions(document: &Document) -> usize {
    document
        .units
        .iter()
        .filter(|u| u.role == Role::Invocable)
        .count()
}

/// The calls in `document`, and how many of them resolved to something.
fn calls(document: &Document) -> (usize, usize) {
    let calls = document.units.iter().flat_map(|u| &u.calls);
    let resolved = calls.clone().filter(|c| !c.targets.is_empty()).count();
    (calls.count(), resolved)
}

/// `n` and `noun`, made plural unless `n` is 1.
pub(crate) fn plural(n: usize, noun: &str) -> String {
    match (n, noun.strip_suffix('y')) {
        (1, _) => format!("1 {noun}"),
        (_, Some(stem)) => format!("{n} {stem}ies"),
        _ => format!("{n} {noun}s"),
    }
}
