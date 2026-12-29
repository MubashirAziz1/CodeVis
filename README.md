# Codeviz for Python Codebases

![CodeViz: a 3D map of your codebase's call flow](docs/thumbnail.jpg)

A 3D map of a Python codebase's call flow. Point it at a project, pick a function (a
FastAPI handler, say), and follow everything it calls, level by level.

Your project is only read, never imported or run.

## Install

You need Rust 1.99 or newer. macOS also needs the Xcode command line tools; Linux needs a
C compiler, an X11 or Wayland desktop and a Vulkan driver.

```sh
git clone https://github.com/MubashirAziz1/CodeVis.git
cd CodeVis
cargo install --locked --path crates/codeviz-py
```

The first build takes several minutes.

Optionally, install a type checker so that more method calls are resolved:

```sh
uv tool install basedpyright
```

pyright, ty and pyrefly work too. Choose one with `--resolve`, or use `--resolve syntax`
for none.

## Use

Try the included demo, a small FastAPI service, from this directory:

```sh
codeviz-py view demo/out/fastapi-server.json --focus orders.place
```

Then your own project:

```sh
cd path/to/your/project
codeviz-py view .                                   # analyze it and open the map
codeviz-py view . --focus orders.place              # open a function's journey
codeviz-py view . --focus 'POST /users' --depth 2   # open a route's, two levels deep
codeviz-py analyze . -o app.json                    # save the analysis
codeviz-py view app.json                            # open it later
```

Tests are left out unless you pass `--include-tests`.

## The map

Each sphere is a module and each dot inside it a function. Select a function to see its
callers and its calls, or open its **journey**: the tree of everything it calls, with a
panel below showing the calls in the order they run.

| Color | Meaning |
| --- | --- |
| White | the selected function, or the journey's start |
| Violet | functions that call it |
| Blue | functions it calls |
| Amber | calls further down the journey |
| Pink | the call you are on |

## Keys

| Key | Does |
| --- | --- |
| click | select a function |
| `Enter` | open its journey |
| arrows | move through the journey |
| `.` `,` | show a level more, or less |
| `X` | zoom into a module, and back out |
| `-` `=` | hide far modules, or show them again |
| `/` | search |
| `F` `R` | fit what is selected, or the whole map |
| `Backspace` | go back |
| `Esc` | step out one level |
| `H` | list every key |

Drag to turn the map, right-drag to pan, scroll to zoom.

## What it understands

- **Code**: functions, methods, lambdas, closures, branches, loops, exceptions and `async`.
- **Entry points**: FastAPI, Starlette, Flask, aiohttp and Django routes, click and typer
  commands, celery and dramatiq tasks, `[project.scripts]` and `__main__` blocks.

Calls it can only guess at are drawn faint. Calls made by operators, iteration and
`__getattr__` are not shown.

## Project layout

| Path | Role |
| --- | --- |
| `crates/codeviz-py` | command line |
| `crates/codeviz-python` | Python analyzer |
| `crates/codeviz-ir` | document format |
| `crates/codeviz-core` | journeys and the ways they can end |
| `crates/codeviz-layout` | 3D layout |
| `crates/codeviz-viewer` | 3D viewer |
| `demo` | example FastAPI project |
| `tools` | development scripts |

## License

Based on [Code-Explorer](https://github.com/SilasMarvin/Code-Explorer) by Silas Marvin.
Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
