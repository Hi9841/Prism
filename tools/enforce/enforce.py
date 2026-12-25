# /// script
# requires-python = ">=3.13"
# dependencies = ["ast-grep-py==0.51.4", "pyyaml==6.0.3"]
# ///
"""A small linter for the rules of one repository.

    uv run tools/enforce/enforce.py [RULE ...]    check every rule, or the ones named
    uv run enforce.py init REPO [STARTER ...]     copy the linter and starter rules into REPO
    uv run enforce.py tree LANGUAGE CODE          show how CODE parses, to write a rule

Each file in `rules/` next to this script is one rule: YAML for a shape of code, or
Python for anything deeper. The examples of a rule run before the rule does, so a
rule that cannot fail stops the run. It reads the files git does not ignore, changes
nothing, and prints problems in a fixed order.

Exit codes: 0 clean, 1 the code breaks a rule, 2 a rule is broken.
"""

import importlib.util
import re
import shutil
import subprocess
import sys
from pathlib import Path, PurePosixPath

import yaml
from ast_grep_py import SgRoot

HERE = Path(__file__).resolve().parent
JS = {
    ".ts": "typescript", ".mts": "typescript", ".cts": "typescript", ".tsx": "tsx",
    ".js": "javascript", ".jsx": "javascript", ".mjs": "javascript", ".cjs": "javascript",
}  # fmt: skip
# One language name covers every extension, so a rule for `js` cannot miss `.tsx`.
LANGUAGES = {
    "js": JS,
    "rust": {".rs": "rust"},
    "python": {".py": "python", ".pyi": "python"},
    "go": {".go": "go"},
    "c": {".c": "c", ".h": "c"},
    "cpp": {".cpp": "cpp", ".cc": "cpp", ".cxx": "cpp", ".hpp": "cpp", ".hh": "cpp"},
    "csharp": {".cs": "csharp"},
    "java": {".java": "java"},
    "kotlin": {".kt": "kotlin", ".kts": "kotlin"},
    "swift": {".swift": "swift"},
    "bash": {".sh": "bash", ".bash": "bash"},
    "css": {".css": "css"},
}
PARSERS = {suffix: parser for suffixes in LANGUAGES.values() for suffix, parser in suffixes.items()}
IGNORE = re.compile(r"enforce-ignore\s+([\w-]+)(?:\s*:\s*(.*?))?\s*(?:\*/|-->)?\s*$")


class BrokenRule(Exception):
    pass


def as_list(value):
    return value if isinstance(value, list | tuple) else [value]


class Repo:
    """The files a rule can see: the repository, or the files of one example."""

    def __init__(self, paths, read, example=False):
        self.paths, self._read, self._example = sorted(paths), read, example
        self._text, self._trees = {}, {}

    def files(self, files="**", ignores=(), language=None):
        """Paths that match a glob. A glob that matches nothing is a mistake, except in an example."""
        for glob in [*as_list(files), *as_list(ignores)]:
            if glob.startswith(("./", "/")) or "\\" in glob:
                raise BrokenRule(f"write `{glob}` relative to the repository, with forward slashes")

        def matches(path, globs):
            return any(PurePosixPath(path).full_match(glob) for glob in as_list(globs))

        # An exempt file that is gone is stale. An exempt pattern may match nothing today.
        for glob in [*as_list(files), *(glob for glob in as_list(ignores) if "*" not in glob)]:
            if not self._example and not any(matches(path, glob) for path in self.paths):
                raise BrokenRule(f"`{glob}` matches no file")
        suffixes = LANGUAGES[language] if language else None
        found = [p for p in self.paths if matches(p, files) and (not suffixes or PurePosixPath(p).suffix in suffixes)]
        if not found and not self._example:
            raise BrokenRule("no file has this language and path")
        return [path for path in found if not matches(path, ignores)]

    def read(self, path):
        if path not in self._text:
            self._text[path] = self._read(path)
        return self._text[path]

    def tree(self, path):
        """The root syntax node of a file."""
        if path not in self._trees:
            self._trees[path] = SgRoot(self.read(path), PARSERS[PurePosixPath(path).suffix]).root()
        return self._trees[path]


class YamlRule:
    """A shape of code that must not appear."""

    def __init__(self, file):
        data = yaml.safe_load(file.read_text(encoding="utf-8"))
        required = {"language", "rule", "message", "bad", "good"}
        if not isinstance(data, dict):
            raise BrokenRule("expected a mapping")
        if unknown := sorted(set(data) - required - {"files", "ignores", "constraints", "utils"}):
            raise BrokenRule(f"unknown key: {', '.join(unknown)}")
        if missing := sorted(key for key in required if not data.get(key)):
            raise BrokenRule(f"missing: {', '.join(missing)}")
        if data["language"] not in LANGUAGES:
            raise BrokenRule(f"`language` must be one of: {', '.join(LANGUAGES)}")
        self.data, self.message = data, data["message"]
        self.matcher = {key: data[key] for key in ("rule", "constraints", "utils") if key in data}
        suffix = next(iter(LANGUAGES[data["language"]]))
        self.bad, self.good = ([{f"example{suffix}": code} for code in as_list(data[key])] for key in ("bad", "good"))

    def check(self, repo):
        # The paths of a rule do not apply to its examples.
        scope = {} if repo._example else {key: self.data[key] for key in ("files", "ignores") if key in self.data}
        for path in repo.files(**scope, language=self.data["language"]):
            for node in repo.tree(path).find_all(self.matcher):
                yield path, node


class PythonRule:
    """A `check(repo)` function that yields what is wrong."""

    def __init__(self, file):
        spec = importlib.util.spec_from_file_location(file.stem.replace("-", "_"), file)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        if missing := [name for name in ("MESSAGE", "BAD", "GOOD", "check") if not getattr(module, name, None)]:
            raise BrokenRule(f"missing: {', '.join(missing)}")
        self.message, self.bad, self.good, self.check = module.MESSAGE, module.BAD, module.GOOD, module.check


def problems_of(rule, repo):
    """Yield (path, line, column, message). A rule yields a path, a node or line number, and maybe a message."""
    for path, place, *message in rule.check(repo):
        line, column = (
            (place, 1) if isinstance(place, int) else (place.range().start.line + 1, place.range().start.column + 1)
        )
        yield path, line, column, message[0] if message else rule.message


def test_examples(rule):
    for kind, examples, wanted in (("bad", rule.bad, True), ("good", rule.good, False)):
        for files in examples:
            repo = Repo(files, files.__getitem__, example=True)
            shown = " | ".join(" ".join(code.split()) for code in files.values())
            for path in repo.paths:
                if PurePosixPath(path).suffix in PARSERS and repo.tree(path).find({"rule": {"kind": "ERROR"}}):
                    raise BrokenRule(f"`{kind}` example does not parse: {shown}")
            if any(True for _ in problems_of(rule, repo)) != wanted:
                raise BrokenRule(f"{'misses a `bad`' if wanted else 'flags a `good`'} example: {shown}")


def run_rule(file, repo):
    try:
        rule = (PythonRule if file.suffix == ".py" else YamlRule)(file)
        test_examples(rule)
        return list(problems_of(rule, repo))
    except BrokenRule:
        raise
    except Exception as error:  # a rule is code, so it can fail in any way
        raise BrokenRule(f"{type(error).__name__}: {' '.join(str(error).split())}") from None


def check(names):
    git = subprocess.run(["git", "rev-parse", "--show-toplevel"], cwd=HERE, capture_output=True, text=True, check=True)
    root = Path(git.stdout.strip())
    command = ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"]
    listed = subprocess.run(command, cwd=root, capture_output=True, check=True).stdout.decode().split("\0")
    # The rules quote bad code on purpose, so the linter's own folder is not checked.
    own = HERE.relative_to(root).as_posix() + "/"
    paths = {path for path in listed if path and not path.startswith(own) and (root / path).is_file()}
    repo = Repo(paths, lambda path: (root / path).read_text(encoding="utf-8", errors="replace"))

    rules = {file.stem: file for file in sorted((HERE / "rules").iterdir()) if file.suffix in (".yml", ".yaml", ".py")}
    if not rules:
        raise BrokenRule(f"no rules in {HERE / 'rules'}")
    if unknown := [name for name in names if name not in rules]:
        raise BrokenRule(f"no such rule: {', '.join(unknown)}")
    active = [name for name in rules if not names or name in names]

    problems, broken = [], []
    for name in active:
        try:
            found = run_rule(rules[name], repo)
            problems += [(path, line, column, name, message) for path, line, column, message in found]
        except BrokenRule as error:
            broken.append(f"{rules[name].relative_to(root).as_posix()}: {error}")

    ignored = set()
    for path in repo.paths:
        # Documents may mention the comment. Only code can use it.
        if PurePosixPath(path).suffix not in PARSERS or "enforce-ignore" not in repo.read(path):
            continue
        for number, text in enumerate(repo.read(path).splitlines(), 1):
            if not (comment := IGNORE.search(text)):
                continue
            name, reason = comment[1], comment[2]
            hits = {p for p in problems if p[0] == path and p[3] == name and p[1] in (number, number + 1)}
            if name not in rules:
                problems.append((path, number, 1, "enforce-ignore", f"There is no rule `{name}`."))
            elif not reason:
                problems.append((path, number, 1, "enforce-ignore", f"Add the reason: `enforce-ignore {name}: why`."))
            elif hits:
                ignored |= hits
            elif name in active and not broken:
                message = f"Nothing here breaks `{name}`. Remove the comment."
                problems.append((path, number, 1, "enforce-ignore", message))

    for message in broken:
        print(f"broken rule {message}", file=sys.stderr)
    problems = sorted(set(problems) - ignored)
    for path, line, column, name, message in problems:
        print(f"{path}:{line}:{column}: {name}: {message}")
    print(f"enforce: {len(active)} rules, {len(paths)} files, {len(problems)} problems, {len(ignored)} ignored")
    return 2 if broken else 1 if problems else 0


def tree(language, source):
    if language not in LANGUAGES:
        raise BrokenRule(f"language must be one of: {', '.join(LANGUAGES)}")

    def show(node, depth):
        print(f"{'  ' * depth}{node.kind()}  {' '.join(node.text().split())[:60]}")
        for child in node.children():
            if child.is_named():
                show(child, depth + 1)

    show(SgRoot(source, next(iter(LANGUAGES[language].values()))).root(), 0)
    return 0


def init(repo, starters):
    target = Path(repo) / "tools" / "enforce"
    available = {file.stem: file for file in sorted((HERE.parent / "starters").iterdir())}
    if unknown := [name for name in starters if name not in available]:
        raise BrokenRule(f"no such starter: {', '.join(unknown)}. Available: {', '.join(available)}")
    (target / "rules").mkdir(parents=True, exist_ok=True)
    shutil.copy(__file__, target / "enforce.py")
    for name in starters:
        rule = target / "rules" / available[name].name
        if not rule.exists():
            shutil.copy(available[name], rule)
        print(rule)
    print(f"Run: uv run {(target / 'enforce.py').relative_to(repo).as_posix()}")
    return 0


if __name__ == "__main__":
    sys.dont_write_bytecode = True
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stderr.reconfigure(encoding="utf-8")
    try:
        if sys.argv[1:2] == ["init"] and len(sys.argv) > 2:
            sys.exit(init(sys.argv[2], sys.argv[3:]))
        if sys.argv[1:2] == ["tree"] and len(sys.argv) == 4:
            sys.exit(tree(sys.argv[2], sys.argv[3]))
        sys.exit(check(sys.argv[1:]))
    except BrokenRule as error:
        print(f"enforce: {error}", file=sys.stderr)
        sys.exit(2)
