"""Scan a project's repository for the codebase diagram.

Runs inside the account's workspace runtime with the project root as cwd.
Reads files only; prints one JSON object: folders, files (language, lines) and
import edges between files of this repository. Bounded in files and bytes.
"""
import json, os, re, sys

MAX_FILES = 3000
MAX_BYTES = 400_000
SKIP_DIRS = {
    ".git", ".hg", ".svn", "node_modules", "target", "dist", "build", ".build", "out",
    "__pycache__", ".venv", "venv", ".mypy_cache", ".pytest_cache", ".next", ".nuxt",
    "Pods", "DerivedData", ".gradle", ".idea", ".vscode", "vendor", "coverage", ".cache",
    ".terraform", ".dart_tool", "bin", "obj",
}
LANGS = {
    ".rs": "rust", ".py": "python", ".js": "javascript", ".mjs": "javascript", ".cjs": "javascript",
    ".jsx": "javascript", ".ts": "typescript", ".tsx": "typescript", ".swift": "swift",
    ".go": "go", ".java": "java", ".kt": "kotlin", ".kts": "kotlin", ".rb": "ruby", ".php": "php",
    ".c": "c", ".h": "c", ".cc": "cpp", ".cpp": "cpp", ".hpp": "cpp", ".cs": "csharp",
    ".dart": "dart", ".vue": "vue", ".svelte": "svelte", ".html": "html", ".css": "css",
    ".scss": "css", ".sql": "sql", ".sh": "shell", ".md": "markdown", ".json": "json",
    ".toml": "toml", ".yml": "yaml", ".yaml": "yaml",
}
CODE = {"rust", "python", "javascript", "typescript", "swift", "go", "java", "kotlin", "ruby",
        "php", "c", "cpp", "csharp", "dart", "vue", "svelte"}

JS_IMPORT = re.compile(r"""(?:import\s[^'"]*?from\s*|import\s*\(\s*|require\s*\(\s*|export\s[^'"]*?from\s*|import\s+)['"]([^'"]+)['"]""")
PY_FROM = re.compile(r"^\s*from\s+(\.*[\w.]*)\s+import\s+([\w*, ]+)", re.M)
PY_IMPORT = re.compile(r"^\s*import\s+([\w., ]+)", re.M)
RS_MOD = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;", re.M)
RS_USE = re.compile(r"\b(?:use\s+|)crate::(\w+)")
GO_BLOCK = re.compile(r"^import\s*\((.*?)\)", re.M | re.S)
GO_SINGLE = re.compile(r'^import\s+(?:\w+\s+)?"([\w./-]+)"', re.M)
GO_IMPORT = re.compile(r'"([\w./-]+)"')
C_INCLUDE = re.compile(r'^\s*#\s*include\s+"([^"]+)"', re.M)


def walk(root):
    files, dirs, truncated = [], set(), False
    for cur, subdirs, names in os.walk(root):
        subdirs[:] = sorted(d for d in subdirs if d not in SKIP_DIRS and not d.startswith("."))
        rel_dir = os.path.relpath(cur, root)
        if rel_dir != ".":
            dirs.add(rel_dir.replace(os.sep, "/"))
        for n in sorted(names):
            ext = os.path.splitext(n)[1].lower()
            if ext not in LANGS:
                continue
            if len(files) >= MAX_FILES:
                truncated = True
                break
            path = os.path.normpath(os.path.join(rel_dir, n)).replace(os.sep, "/")
            files.append(path)
        if truncated:
            break
    return files, sorted(dirs), truncated


def read(path):
    try:
        with open(path, "rb") as f:
            data = f.read(MAX_BYTES)
        return data.decode("utf-8", "replace")
    except OSError:
        return ""


def resolve_rel(base_dir, spec, known, exts):
    cand = os.path.normpath(os.path.join(base_dir, spec)).replace(os.sep, "/")
    if cand in known:
        return cand
    for e in exts:
        if cand + e in known:
            return cand + e
        if cand + "/index" + e in known:
            return cand + "/index" + e
    return None


def main():
    root = os.getcwd()
    files, dirs, truncated = walk(root)
    known = set(files)
    by_stem = {}
    for f in files:
        by_stem.setdefault(os.path.splitext(f)[0], f)
    py_modules = {os.path.splitext(f)[0].replace("/", "."): f for f in files if f.endswith(".py")}
    out_files, edges = [], set()
    for f in files:
        lang = LANGS[os.path.splitext(f)[1].lower()]
        text = read(f) if lang in CODE or lang in ("html", "css", "sql", "shell") else ""
        lines = text.count("\n") + (1 if text and not text.endswith("\n") else 0) if text else 0
        out_files.append({"path": f, "lang": lang, "lines": lines})
        if not text:
            continue
        base = os.path.dirname(f)
        targets = set()
        if lang in ("javascript", "typescript", "vue", "svelte"):
            for spec in JS_IMPORT.findall(text):
                if spec.startswith("."):
                    t = resolve_rel(base, spec, known, [".ts", ".tsx", ".js", ".mjs", ".jsx", ".vue", ".svelte"])
                    if t:
                        targets.add(t)
        elif lang == "python":
            for mod, names in PY_FROM.findall(text):
                dots = len(mod) - len(mod.lstrip("."))
                name = mod.lstrip(".")
                if dots:
                    pkg = base
                    for _ in range(dots - 1):
                        pkg = os.path.dirname(pkg)
                    key = ".".join(p for p in [pkg.replace("/", "."), name] if p)
                else:
                    key = name
                hit = py_modules.get(key) or py_modules.get(key + ".__init__")
                if hit:
                    targets.add(hit)
                for n in names.split(","):
                    sub = py_modules.get(f"{key}.{n.strip()}") if key else None
                    if sub:
                        targets.add(sub)
            for group in PY_IMPORT.findall(text):
                for mod in group.split(","):
                    mod = mod.strip().split(" ")[0]
                    hit = py_modules.get(mod) or py_modules.get(mod + ".__init__")
                    if hit:
                        targets.add(hit)
        elif lang == "rust":
            src_root = f.split("/src/")[0] + "/src" if "/src/" in f else ("src" if f.startswith("src/") else base)
            for m in RS_MOD.findall(text):
                for cand in (f"{base}/{m}.rs", f"{base}/{m}/mod.rs",
                             f"{os.path.splitext(f)[0]}/{m}.rs"):
                    cand = cand.lstrip("/")
                    if cand in known:
                        targets.add(cand)
                        break
            for m in set(RS_USE.findall(text)):
                for cand in (f"{src_root}/{m}.rs", f"{src_root}/{m}/mod.rs"):
                    if cand in known:
                        targets.add(cand)
                        break
        elif lang == "go":
            specs = GO_SINGLE.findall(text) + [s for b in GO_BLOCK.findall(text) for s in GO_IMPORT.findall(b)]
            for spec in specs:
                tail = spec.rsplit("/", 1)[-1]
                for d in dirs:
                    if d.endswith("/" + tail) or d == tail:
                        for g in files:
                            if g.startswith(d + "/") and g.endswith(".go") and "/" not in g[len(d) + 1:]:
                                targets.add(g)
                                break
        elif lang in ("c", "cpp"):
            for spec in C_INCLUDE.findall(text):
                t = resolve_rel(base, spec, known, [""])
                if t:
                    targets.add(t)
        for t in targets:
            if t != f:
                edges.add((f, t))
    print(json.dumps({
        "root_name": os.path.basename(root.rstrip("/")) or "project",
        "dirs": dirs,
        "files": out_files,
        "edges": [{"from": a, "to": b} for a, b in sorted(edges)][:20000],
        "truncated": truncated,
        "max_files": MAX_FILES,
    }, separators=(",", ":")))


if __name__ == "__main__":
    try:
        main()
    except Exception as e:  # report, never a traceback with paths
        print(json.dumps({"error": type(e).__name__}))
        sys.exit(1)
