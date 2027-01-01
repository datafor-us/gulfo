"""The Python module's reference, from its docstrings: prints {page: markdown} as JSON.

Only parses the source (standard library), so the module needn't be built.
Run by pages.mjs: python3 python_api.py <directory of the package>
"""

import ast
import json
import re
import sys
from pathlib import Path

GROUPS = [
    ("Opening and creating files", ["open", "create", "open_collection", "open_library", "open_analysis",
                                    "open_crosswalk", "open_file", "write_grid", "compact"]),
    ("Files and arrays", ["File", "Array", "Axis", "Selection"]),
    ("Grids", ["RegularGrid", "IrregularGrid", "clean_coverage", "detect_quantum", "snap", "Grid", "Grids"]),
    ("Collections and libraries", ["Collection", "write_collection_index", "Library", "Dataset", "DatasetArray",
                                   "build_library", "write_library"]),
    ("Analyses", ["Analysis", "AnalysisOutput"]),
    ("Crosswalks", ["Crosswalk", "write_crosswalk"]),
    ("Settings", ["set_chunk_cache", "chunk_cache_stats", "set_limits", "set_lock_wait", "allow_outside_paths"]),
]
# from the compiled module, which has no Python source
ERRORS = {
    "FormatError": "The file breaks the Gulfo format.",
    "GridNotFound": "No grid source has the grid a file references.",
    "CollectionError": "A collection member disagrees with the collection or its index. It is a `FormatError` too.",
    "AnalysisError": "An analysis is invalid, or can't be evaluated.",
}


def text(doc):
    """A docstring as Markdown."""
    doc = re.sub(r":\w+:`~?([^`]+)`", r"`\1`", doc or "").replace("``", "`")
    parts = re.split(r"(`[^`]*`)", doc)
    return "".join(p if i % 2 else re.sub(r"([<*_\[])", r"\\\1", p) for i, p in enumerate(parts))


def signature(name, fn, drop_first):
    a = fn.args
    if drop_first:
        a.args = a.args[1:]
    returns = f" -> {ast.unparse(fn.returns)}" if fn.returns else ""
    # with spaces around an annotated argument's default
    parts = [re.sub(r"^(\w+: [^=]+)=", r"\1 = ", p) for p in split_args(ast.unparse(a))]
    line = f"{name}({', '.join(parts)}){returns}"
    if len(line) > 88:
        line = f"{name}(\n" + "".join(f"    {p},\n" for p in parts) + f"){returns}"
    return f"```python\n{line}\n```\n"


def split_args(s):
    out, depth, start = [], 0, 0
    for i, c in enumerate(s):
        depth += (c in "([{") - (c in ")]}")
        if c == "," and not depth:
            out.append(s[start:i].strip())
            start = i + 1
    return [p for p in [*out, s[start:].strip()] if p]


def private_keywords(fn):
    """Drop keyword arguments that start with an underscore, with their defaults."""
    a = fn.args
    kept = [(k, d) for k, d in zip(a.kwonlyargs, a.kw_defaults) if not k.arg.startswith("_")]
    a.kwonlyargs, a.kw_defaults = [k for k, _ in kept], [d for _, d in kept]


def attributes(cls, lines):
    """Instance attributes with a `#:` comment before them."""
    out, doc = [], []
    for line in lines[cls.lineno - 1:cls.end_lineno]:
        s = line.strip()
        if s.startswith("#:"):
            doc.append(s[2:].strip())
        elif doc:
            if m := re.match(r"(?:self\.)?([a-z]\w*)\b.*=", s):
                out.append((m[1], " ".join(doc)))
            doc = []
    return out


def members(cls, classes):
    """The class's public members, with those of its private bases first."""
    seen = {}
    bases = [b.id for b in cls.bases if isinstance(b, ast.Name) and b.id.startswith("_") and b.id in classes]
    for c in [*(classes[b] for b in bases), cls]:
        for m in c.body:
            if isinstance(m, ast.FunctionDef) and not m.name.startswith("_"):
                seen[m.name] = m
    return seen.values()


def entry(node, classes, lines):
    out = [f"### `{node.name}`\n"]
    if isinstance(node, ast.FunctionDef):
        private_keywords(node)
        return "\n".join([*out, signature(node.name, node, False), text(ast.get_docstring(node)), ""])
    init = next((m for m in node.body if isinstance(m, ast.FunctionDef) and m.name == "__init__"), None)
    doc = text(ast.get_docstring(node))
    # classes that the module's functions return aren't made by calling them
    if init and node.name in {"RegularGrid", "Grids", "Browser"}:
        private_keywords(init)
        out.append(signature(node.name, init, True))
    if is_dataclass(node):
        out.append(fields(node, lines))
    out += [doc, ""]
    props, methods = [], []
    for m in members(node, classes):
        kinds = {ast.unparse(d) for d in m.decorator_list}
        if any(k.endswith(".setter") for k in kinds):
            continue
        if kinds & {"property", "cached_property", "functools.cached_property"}:
            props.append((m.name, text(ast.get_docstring(m))))
        else:
            methods.append((m, "classmethod" in kinds, "staticmethod" in kinds))
    props = [(n, text(d)) for n, d in attributes(node, lines)] + props
    documented = [(n, d) for n, d in props if d]
    if documented:
        out += [*(f"- `{n}`: {' '.join(d.split())}" for n, d in documented), ""]
    if bare := [f"`{n}`" for n, d in props if not d]:
        out += [("Also has " if documented else "Has ") + ", ".join(bare) + ".", ""]
    for m, on_class, static in methods:
        private_keywords(m)
        name = f"{node.name}.{m.name}" if on_class else m.name
        out += [f"#### `{name}`\n", signature(name, m, not static), text(ast.get_docstring(m)), ""]
    return "\n".join(out)


def fields(cls, lines):
    """A dataclass with its fields, as in the source."""
    shown = [lines[f.lineno - 1] for f in cls.body if isinstance(f, ast.AnnAssign)]
    return "```python\n" + "\n".join([f"class {cls.name}:", *(shown or ["    pass"])]) + "\n```\n"


def is_dataclass(node):
    return isinstance(node, ast.ClassDef) and any(ast.unparse(d).startswith("dataclass") for d in node.decorator_list)


def load(path):
    source = path.read_text(encoding="utf-8")
    tree = ast.parse(source)
    named = {n.name: n for n in tree.body if isinstance(n, (ast.ClassDef, ast.FunctionDef))}
    return tree, named, source.splitlines()


def main(package):
    _, main_, main_lines = load(package / "__init__.py")
    _, geo, geo_lines = load(package / "_irregular.py")
    exported = next(ast.literal_eval(n.value) for n in ast.parse((package / "__init__.py").read_text()).body
                    if isinstance(n, ast.Assign) and ast.unparse(n.targets[0]) == "__all__")
    listed = {n for _, names in GROUPS for n in names} | set(ERRORS) | {"__version__"}
    if missing := set(exported) ^ listed:
        raise SystemExit(f"python_api.py: add to or remove from GROUPS or ERRORS: {', '.join(sorted(missing))}")
    out = []
    for title, names in GROUPS:
        out.append(f"## {title}\n")
        for n in names:
            found, lines = (main_, main_lines) if n in main_ else (geo, geo_lines)
            if n in found:
                out.append(entry(found[n], found, lines))
            elif n == "open_file":
                out.append("### `open_file`\n\nAnother name for [`open`](#open).\n")
            else:
                raise SystemExit(f"python_api.py: {n} isn't defined in the package")
    out.append("## Errors\n\n" + "\n".join(f"- `{n}`: {d}" for n, d in ERRORS.items()) + "\n")
    pages = {"gulfo": "\n".join(out)}
    for name in ("browse", "stream"):
        tree, named, lines = load(package / f"{name}.py")
        public = [n for n in named.values() if not n.name.startswith("_")]
        events = [n for n in public if is_dataclass(n)]
        body = [text(ast.get_docstring(tree)), ""]
        body += [entry(n, named, lines).replace("### ", "## ", 1).replace("#### ", "### ") for n in public if n not in events]
        if events:
            body.append("## Events\n")
            for n in events:
                body.append(f"### `{n.name}`\n\n{fields(n, lines)}\n{text(ast.get_docstring(n))}\n")
        pages[name] = "\n".join(body)
    json.dump(pages, sys.stdout)


main(Path(sys.argv[1]))
