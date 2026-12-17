"""Guest-side Python symbol queries for Daytona. Never import project code."""

import hashlib
import json
import os
from pathlib import Path
import sys
import tokenize
from urllib.parse import unquote


def symbols(path, query):
    # Tokenization still finds declarations while the last expression is
    # incomplete. LSP columns count UTF-16 code units, not Python characters.
    with tokenize.open(path) as source:
        previous = None
        for token in tokenize.generate_tokens(source.readline):
            if previous in ("class", "def") and token.type == tokenize.NAME:
                name = token.string
                if query in name.casefold():
                    def position(pair):
                        row, col = pair
                        units = len(token.line[:col].encode("utf-16-le")) // 2
                        return {"line": row - 1, "character": units}

                    yield {
                        "name": name,
                        "kind": 5 if previous == "class" else 12,
                        "location": {
                            "uri": path.as_uri(),
                            "range": {"start": position(token.start), "end": position(token.end)},
                        },
                    }
            previous = token.string


def request(op, args):
    if args.get("languageId") != "python":
        return 501, "symbol lookup supports Python only"
    project = Path(args["pathToProject"]).resolve()
    if not project.is_dir():
        return 404, "project directory not found"
    key = hashlib.sha256(os.fsencode(project)).hexdigest()
    state = Path("/tmp/.hm-daytona/lsp") / key
    if op == "start":
        state.mkdir(parents=True, exist_ok=True)
        return 200, {}
    if not state.is_dir():
        return 404, "start the language service first"
    if op == "stop":
        for marker in state.glob("*.open"):
            marker.unlink(missing_ok=True)
        state.rmdir()
        return 200, {}
    if op == "workspacesymbols":
        files = project.rglob("*.py")
    else:
        uri = args["uri"]
        if not uri.startswith("file://"):
            return 400, "expected a file URI"
        path = Path(unquote(uri[7:])).resolve()
        marker = state / (hashlib.sha256(os.fsencode(path)).hexdigest() + ".open")
        if op == "did-close":
            marker.unlink(missing_ok=True)
            return 200, {}
        if not path.is_file():
            return 404, "document not found"
        if op == "did-open":
            marker.touch()
            return 200, {}
        files = [path]
    result = []
    for path in files:
        try:
            if path.is_file() and not path.is_symlink():
                result.extend(symbols(path, args.get("query", "").casefold()))
        except (OSError, SyntaxError, UnicodeError, tokenize.TokenError):
            # Keep declarations found before a malformed line.
            continue
    return 200, result


if __name__ == "__main__":
    try:
        answer = request(sys.argv[1], json.loads(sys.argv[2]))
    except (KeyError, TypeError, ValueError, AttributeError) as exc:
        answer = 400, str(exc)
    print(json.dumps(answer))
