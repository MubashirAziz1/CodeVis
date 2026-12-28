//! Call resolution from a Python type checker, asked over the language server protocol
//! where the name of each call is defined.
//!
//! Rust-analyzer writes a whole index at once; the Python checkers have no such
//! command, but all of them serve `textDocument/definition` or the like. Only names the project
//! defines something under are asked about, what `len` or `.append` are being no
//! question, and of those the ones the syntax does not settle.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt::Write as _,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Mutex,
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    thread::ScopedJoinHandle,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use crate::{
    Error,
    extract::{Extraction, Site},
};

/// A position in a file: its path relative to the analyzed root, then the zero-based
/// line and byte column, as tree-sitter counts them.
pub(crate) type Position = (String, u32, u32);

/// What the type checker says a name is defined as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Answer {
    /// Places in the analyzed source.
    At(Vec<Position>),
    /// Only outside it: the standard library, a dependency.
    Outside,
}

pub(crate) type Answers = HashMap<Position, Answer>;

/// How long a server may say nothing while it owes an answer.
const PATIENCE: Duration = Duration::from_secs(120);
/// How long it gets to end by itself.
const GOODBYE: Duration = Duration::from_secs(3);
/// Servers run at once: each holds the types of what it was asked about in memory.
const SERVERS: usize = 4;
/// Fewest files worth starting another server for.
const SHARE: usize = 40;

/// A type checker this knows how to ask, best first: how well each does on code with
/// few annotations, and then how fast it is.
const CHECKERS: [(&str, &str, &[&str]); 4] = [
    ("basedpyright", "basedpyright-langserver", PYRIGHT),
    ("pyright", "pyright-langserver", PYRIGHT),
    ("ty", "ty", &["server"]),
    ("pyrefly", "pyrefly", &["lsp"]),
];
const PYRIGHT: &[&str] = &["--stdio"];

/// An installed type checker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checker {
    /// `basedpyright`, `pyright`, `ty` or `pyrefly`.
    pub name: &'static str,
    pub program: PathBuf,
    arguments: &'static [&'static str],
}

/// The names [`Checker::find`] knows, best first.
pub fn checker_names() -> impl Iterator<Item = &'static str> {
    CHECKERS.iter().map(|(name, ..)| *name)
}

impl Checker {
    /// Whether it does everything on one thread, so that several share the work well.
    fn single_threaded(&self) -> bool {
        self.arguments == PYRIGHT
    }

    /// The request for where a name comes from. Pyright answers `definition` for one a
    /// stub declares by searching for the source behind the stub, which takes seconds
    /// for some of the standard library's; `declaration` is the stub.
    fn question(&self) -> &'static str {
        if self.arguments == PYRIGHT {
            "textDocument/declaration"
        } else {
            "textDocument/definition"
        }
    }

    /// The type checker called `name`, or the best one installed: on `PATH`, or in a
    /// virtual environment of the project `root` is in.
    #[must_use]
    pub fn find(root: &Path, name: Option<&str>) -> Option<Self> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut directories: Vec<PathBuf> = std::env::split_paths(&path).collect();
        for around in root.ancestors().take(4) {
            directories.extend(environment(around).map(|venv| programs(&venv)));
        }
        CHECKERS
            .iter()
            .filter(|(known, ..)| name.is_none_or(|n| n == *known))
            .find_map(|(name, program, arguments)| {
                let program = directories
                    .iter()
                    .find_map(|dir| executable(dir, program))?;
                Some(Self {
                    name,
                    program,
                    arguments,
                })
            })
    }
}

/// A project's virtual environment.
fn environment(project: &Path) -> Option<PathBuf> {
    [".venv", "venv"]
        .iter()
        .map(|name| project.join(name))
        .find(|dir| dir.join("pyvenv.cfg").is_file())
}

fn programs(environment: &Path) -> PathBuf {
    environment.join(if cfg!(windows) { "Scripts" } else { "bin" })
}

fn executable(dir: &Path, name: &str) -> Option<PathBuf> {
    let extensions: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd"]
    } else {
        &[""]
    };
    extensions
        .iter()
        .map(|extension| dir.join(format!("{name}{extension}")))
        .find(|path| path.is_file())
}

/// A file as the server sees it.
pub(crate) struct Text {
    pub(crate) uri: String,
    pub(crate) path: PathBuf,
    pub(crate) source: String,
}

/// Asks `checker` about the calls in `files`, one run for each project they are in.
///
/// # Errors
/// Fails if the type checker cannot be run. When it gives up part way, what it said
/// until then is used, and a note says so.
pub(crate) fn ask(
    checker: &Checker,
    root: &Path,
    projects: &[PathBuf],
    files: &[Text],
    extraction: &Extraction,
    unsettled: &[Vec<bool>],
    notes: &mut Vec<String>,
) -> Result<Answers, Error> {
    let start = Instant::now();
    let texts: Vec<Lines<'_>> = files.iter().map(|f| Lines::new(&f.source)).collect();
    let by_path: HashMap<String, usize> = files
        .iter()
        .enumerate()
        .map(|(at, file)| (comparable(&file.path.to_string_lossy()), at))
        .collect();
    let mut questions = questions(extraction, unsettled, files);
    // Each file goes with the innermost project around it.
    let mut runs: Vec<(PathBuf, Vec<usize>)> = Vec::new();
    for (at, file) in files.iter().enumerate() {
        if questions.get(at).is_none_or(Vec::is_empty) {
            continue;
        }
        let project = projects
            .iter()
            .filter(|p| file.path.starts_with(p))
            .max_by_key(|p| p.components().count())
            .map_or(root, PathBuf::as_path);
        match runs.iter_mut().find(|(known, _)| known == project) {
            Some((_, files)) => files.push(at),
            None => runs.push((project.to_path_buf(), vec![at])),
        }
    }
    let ran = runs.len();
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let servers = SERVERS.min(cores.div_ceil(2));
    if checker.single_threaded() {
        runs = runs
            .into_iter()
            .flat_map(|(project, asked)| {
                let share = asked.len().div_ceil(servers).max(SHARE);
                let shares: Vec<_> = asked.chunks(share).map(<[usize]>::to_vec).collect();
                shares
                    .into_iter()
                    .map(move |share| (project.clone(), share))
            })
            .collect();
    }
    let work: Vec<Run> = runs
        .into_iter()
        .map(|(project, asked)| {
            let questions = asked
                .into_iter()
                .filter_map(|at| Some((at, std::mem::take(questions.get_mut(at)?))));
            Run {
                project,
                questions: questions.collect(),
            }
        })
        .collect();
    let queue = Mutex::new(VecDeque::from(work));
    let next = || queue.lock().ok()?.pop_front();
    let work = || -> Result<(Answers, Vec<String>), Error> {
        let (mut answers, mut notes) = (Answers::new(), Vec::new());
        while let Some(run) = next() {
            let mut session = Session::start(checker, &run.project)?;
            let told = session.greet().and_then(|()| {
                session.converse(files, &texts, &by_path, &run.questions, &mut answers)
            });
            if let Err(reason) = told {
                notes.push(format!(
                    "{} stopped in {}: {reason}; the calls it did not get to are resolved \
                     from the syntax",
                    checker.name,
                    named(&run.project, root),
                ));
            }
            session.end();
        }
        Ok((answers, notes))
    };
    let mut answers = Answers::new();
    let told: Vec<_> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..servers).map(|_| scope.spawn(work)).collect();
        workers.into_iter().map(ScopedJoinHandle::join).collect()
    });
    for told in told {
        let (more, trouble) = told.map_err(|_| Error::Panicked)??;
        answers.extend(more);
        notes.extend(trouble);
    }
    notes.push(format!(
        "{} looked up {} names in {ran} {} ({:.1} s)",
        checker.name,
        answers.len(),
        if ran == 1 { "project" } else { "projects" },
        start.elapsed().as_secs_f32()
    ));
    Ok(answers)
}

/// What one server is asked.
struct Run {
    project: PathBuf,
    questions: Vec<(usize, Vec<(u32, u32)>)>,
}

/// A project as a note names it.
fn named(project: &Path, root: &Path) -> String {
    match project.strip_prefix(root) {
        Ok(inside) if !inside.as_os_str().is_empty() => {
            inside.display().to_string().replace('\\', "/")
        }
        _ => "the project".to_owned(),
    }
}

/// Where in each file to ask what a name is, in order.
fn questions(
    extraction: &Extraction,
    unsettled: &[Vec<bool>],
    files: &[Text],
) -> Vec<Vec<(u32, u32)>> {
    let mut functions: HashSet<&str> = HashSet::new();
    let mut properties: HashSet<&str> = HashSet::new();
    let mut classes: HashSet<&str> = HashSet::new();
    for unit in &extraction.units {
        if unit.traits.property {
            properties.insert(&unit.name);
        } else if unit.name_at.is_some() {
            functions.insert(&unit.name);
        }
    }
    for class in &extraction.classes {
        classes.insert(&extraction.units[class.unit].name);
    }
    let at: HashMap<&str, usize> = files
        .iter()
        .enumerate()
        .map(|(at, file)| (file.uri.as_str(), at))
        .collect();
    let mut questions = vec![Vec::new(); files.len()];
    let calls = extraction.units.iter().zip(unsettled);
    let calls = calls.flat_map(|(unit, open)| unit.calls.iter().zip(open));
    for (call, _) in calls.filter(|(_, open)| **open) {
        let name = call.text.rsplit('.').next().unwrap_or(&call.text);
        let worth_it = match call.site {
            Site::Load | Site::Store => properties.contains(name),
            Site::Reference => functions.contains(name),
            Site::Call | Site::Implied => functions.contains(name) || classes.contains(name),
        };
        if let (true, Some(place), Some(file)) =
            (worth_it, call.name_at, at.get(call.location.uri.as_str()))
        {
            questions[*file].push(place);
        }
    }
    for places in &mut questions {
        places.sort_unstable();
        places.dedup();
    }
    questions
}

/// A running server, and what is written to and read from it on threads of their own,
/// so that neither side waits for the other to read.
struct Session {
    child: Child,
    to: Option<Sender<Value>>,
    from: Receiver<Value>,
    project: PathBuf,
    question: &'static str,
    next: i64,
    /// Whether it counts columns in UTF-8 bytes rather than UTF-16 units.
    bytes: bool,
}

impl Session {
    fn start(checker: &Checker, project: &Path) -> Result<Self, Error> {
        let failed = |source| Error::Checker {
            name: checker.name,
            source,
        };
        let mut child = Command::new(&checker.program)
            .args(checker.arguments)
            .current_dir(project)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(failed)?;
        let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(failed(std::io::ErrorKind::BrokenPipe.into()));
        };
        let (to, outgoing) = channel::<Value>();
        std::thread::spawn(move || {
            for message in outgoing {
                let body = message.to_string();
                let sent = write!(stdin, "Content-Length: {}\r\n\r\n{body}", body.len())
                    .and_then(|()| stdin.flush());
                if sent.is_err() {
                    break;
                }
            }
        });
        let (incoming, from) = channel();
        std::thread::spawn(move || {
            let mut stdout = BufReader::new(stdout);
            while let Some(message) = read(&mut stdout) {
                if incoming.send(message).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            to: Some(to),
            from,
            project: project.to_path_buf(),
            question: checker.question(),
            next: 0,
            bytes: false,
        })
    }

    fn send(&self, mut message: Value) {
        message["jsonrpc"] = json!("2.0");
        if let Some(to) = &self.to {
            // A server that is gone is noticed when it answers nothing.
            let _ = to.send(message);
        }
    }

    fn request(&mut self, method: &str, params: &Value) -> i64 {
        self.next += 1;
        self.send(json!({ "id": self.next, "method": method, "params": params }));
        self.next
    }

    fn notify(&self, method: &str, params: &Value) {
        self.send(json!({ "method": method, "params": params }));
    }

    /// The next answer to a request of ours; what the server asks is answered here.
    fn receive(&self) -> Result<(i64, Value), String> {
        loop {
            let message = match self.from.recv_timeout(PATIENCE) {
                Ok(message) => message,
                Err(RecvTimeoutError::Disconnected) => return Err("it ended".to_owned()),
                Err(RecvTimeoutError::Timeout) => {
                    return Err(format!("no answer in {} s", PATIENCE.as_secs()));
                }
            };
            match (message.get("method"), message.get("id")) {
                (Some(method), Some(id)) => {
                    let result = if method == "workspace/configuration" {
                        self.configuration(&message["params"]["items"])
                    } else {
                        Value::Null
                    };
                    self.send(json!({ "id": id, "result": result }));
                }
                (None, Some(id)) => {
                    let id = id.as_i64().unwrap_or(-1);
                    return Ok((id, message));
                }
                _ => {}
            }
        }
    }

    /// Settings by section: which Python to take dependencies from, and that nobody
    /// reads the diagnostics.
    fn configuration(&self, items: &Value) -> Value {
        let python = environment(&self.project)
            .and_then(|venv| executable(&programs(&venv), "python"))
            .map(|python| python.display().to_string());
        let analysis = json!({
            "diagnosticMode": "openFilesOnly",
            "typeCheckingMode": "off",
            "autoSearchPaths": true,
            "useLibraryCodeForTypes": true,
        });
        let each = items.as_array().into_iter().flatten().map(|item| {
            match item["section"].as_str().unwrap_or_default() {
                "python" => match &python {
                    Some(python) => json!({ "pythonPath": python, "analysis": analysis }),
                    None => json!({ "analysis": analysis }),
                },
                "python.analysis" | "basedpyright.analysis" => analysis.clone(),
                "basedpyright" | "pyright" => json!({ "analysis": analysis }),
                _ => json!({}),
            }
        });
        Value::Array(each.collect())
    }

    fn greet(&mut self) -> Result<(), String> {
        let uri = file_uri(&self.project);
        let id = self.request(
            "initialize",
            &json!({
                "processId": std::process::id(),
                "rootUri": uri,
                "workspaceFolders": [{ "uri": uri, "name": "project" }],
                "capabilities": {
                    "general": { "positionEncodings": ["utf-8", "utf-16"] },
                    "textDocument": {
                        "definition": { "linkSupport": true },
                        "declaration": { "linkSupport": true },
                    },
                    "workspace": { "configuration": true, "workspaceFolders": true },
                },
            }),
        );
        let answer = loop {
            let (answered, message) = self.receive()?;
            if answered == id {
                break message;
            }
        };
        if let Some(error) = answer.get("error") {
            return Err(error["message"].as_str().unwrap_or("an error").to_owned());
        }
        self.bytes = answer["result"]["capabilities"]["positionEncoding"] == "utf-8";
        self.notify("initialized", &json!({}));
        Ok(())
    }

    /// Asks every question. All files are opened first: pyright forgets the types it
    /// has worked out whenever one is opened or closed.
    fn converse(
        &mut self,
        files: &[Text],
        texts: &[Lines<'_>],
        by_path: &HashMap<String, usize>,
        questions: &[(usize, Vec<(u32, u32)>)],
        answers: &mut Answers,
    ) -> Result<(), String> {
        for (at, _) in questions {
            self.notify(
                "textDocument/didOpen",
                &json!({ "textDocument": {
                    "uri": file_uri(&files[*at].path),
                    "languageId": "python",
                    "version": 1,
                    "text": files[*at].source,
                }}),
            );
        }
        let mut waiting: HashMap<i64, (usize, u32, u32)> = HashMap::new();
        for (at, places) in questions {
            let uri = file_uri(&files[*at].path);
            for &(line, column) in places {
                let character = if self.bytes {
                    column
                } else {
                    texts[*at].units(line, column)
                };
                let id = self.request(
                    self.question,
                    &json!({
                        "textDocument": { "uri": uri },
                        "position": { "line": line, "character": character },
                    }),
                );
                waiting.insert(id, (*at, line, column));
            }
        }
        while !waiting.is_empty() {
            let (id, message) = self.receive()?;
            let Some((at, line, column)) = waiting.remove(&id) else {
                continue;
            };
            if let Some(answer) = self.answer(&message["result"], files, texts, by_path) {
                answers.insert((files[at].uri.clone(), line, column), answer);
            }
        }
        Ok(())
    }

    fn answer(
        &self,
        result: &Value,
        files: &[Text],
        texts: &[Lines<'_>],
        by_path: &HashMap<String, usize>,
    ) -> Option<Answer> {
        let places = match result {
            Value::Array(places) => places.as_slice(),
            Value::Object(_) => std::slice::from_ref(result),
            _ => &[],
        };
        if places.is_empty() {
            return None;
        }
        let mut ours = Vec::new();
        for place in places {
            // A `LocationLink`, or a plain `Location`.
            let uri = place["targetUri"].as_str().or(place["uri"].as_str())?;
            let range = if place["targetSelectionRange"].is_object() {
                &place["targetSelectionRange"]
            } else {
                &place["range"]
            };
            let Some(&at) = by_path.get(&comparable(&uri_path(uri))) else {
                continue;
            };
            let number = |key: &str| u32::try_from(range["start"][key].as_u64()?).ok();
            let (line, character) = (number("line")?, number("character")?);
            let column = if self.bytes {
                character
            } else {
                texts[at].bytes(line, character)
            };
            ours.push((files[at].uri.clone(), line, column));
        }
        Some(if ours.is_empty() {
            Answer::Outside
        } else {
            Answer::At(ours)
        })
    }

    fn end(mut self) {
        self.request("shutdown", &Value::Null);
        self.notify("exit", &Value::Null);
        self.to = None;
        let start = Instant::now();
        while start.elapsed() < GOODBYE {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The next message: headers, an empty line, and as many bytes as they say.
fn read(from: &mut impl BufRead) -> Option<Value> {
    let mut length = 0;
    loop {
        let mut line = String::new();
        if from.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().ok()?;
        }
    }
    let mut body = vec![0; length];
    from.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

/// A text's lines, for turning byte columns into UTF-16 ones and back.
struct Lines<'t>(Vec<&'t str>);

impl<'t> Lines<'t> {
    fn new(text: &'t str) -> Self {
        Self(text.split('\n').collect())
    }

    fn line(&self, line: u32) -> &'t str {
        usize::try_from(line)
            .ok()
            .and_then(|line| self.0.get(line).copied())
            .unwrap_or_default()
    }

    fn units(&self, line: u32, column: u32) -> u32 {
        let before = usize::try_from(column)
            .ok()
            .and_then(|column| self.line(line).get(..column));
        before.map_or(column, |text| {
            u32::try_from(text.encode_utf16().count()).unwrap_or(column)
        })
    }

    fn bytes(&self, line: u32, character: u32) -> u32 {
        let mut units = 0;
        for (at, c) in self.line(line).char_indices() {
            if units >= character {
                return u32::try_from(at).unwrap_or(character);
            }
            units += u32::try_from(c.len_utf16()).unwrap_or(1);
        }
        u32::try_from(self.line(line).len()).unwrap_or(character)
    }
}

fn file_uri(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    let mut uri = "file://".to_owned();
    if !path.starts_with('/') {
        uri.push('/');
    }
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~:".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            // Writing to a string cannot fail.
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}

fn uri_path(uri: &str) -> String {
    let path = uri.strip_prefix("file://").unwrap_or(uri).as_bytes();
    let mut decoded = Vec::with_capacity(path.len());
    let mut at = 0;
    while let Some(&byte) = path.get(at) {
        let escaped = (byte == b'%')
            .then(|| path.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        decoded.push(escaped.unwrap_or(byte));
        at += if escaped.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// A path as the same text however a server writes it: Windows drives come back in
/// lower case, or with a slash before them.
fn comparable(path: &str) -> String {
    let path = path.replace('\\', "/");
    let path = path.trim_start_matches('/');
    if cfg!(windows) {
        path.to_lowercase()
    } else {
        path.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_convert_both_ways_past_wide_characters() {
        let lines = Lines::new("a = 1\nname = \"é😀\"; call()\n");
        let line = lines.line(1);
        let byte = u32::try_from(line.find("call").unwrap_or_default()).unwrap_or_default();
        let unit = lines.units(1, byte);
        assert_eq!((byte, unit), (17, 14));
        assert_eq!(lines.bytes(1, unit), byte);
    }

    #[test]
    fn paths_survive_a_round_trip_through_a_uri() {
        let path = Path::new("/work/my project/é.py");
        let uri = file_uri(path);
        assert_eq!(uri, "file:///work/my%20project/%C3%A9.py");
        assert_eq!(uri_path(&uri), "/work/my project/é.py");
        assert_eq!(
            comparable("D:\\a\\b.py"),
            comparable(&uri_path("file:///D%3A/a/b.py"))
        );
    }
}
