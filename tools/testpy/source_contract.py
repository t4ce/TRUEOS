"""Read production Rust declarations without relying on comment or brace text."""

from __future__ import annotations

from pathlib import Path
import os
import re


ROOT = Path(__file__).resolve().parents[2]


def toolchain() -> str:
    """Return the repository-pinned Rust channel used by every testpy gate."""
    match = re.search(
        r'^channel\s*=\s*"([^"]+)"',
        (ROOT / "rust-toolchain.toml").read_text(),
        re.MULTILINE,
    )
    if not match:
        raise RuntimeError("repository Rust toolchain channel missing")
    return match.group(1)


def sibling(name: str, env_var: str | None = None) -> Path:
    """Resolve an optional sibling checkout without baking in its location."""
    configured = os.environ.get(env_var) if env_var else None
    return Path(configured).expanduser() if configured else ROOT.parent / name


def _mask(source: str) -> str:
    """Replace comments and literals with whitespace while preserving offsets."""
    out = list(source)
    index = 0
    length = len(source)
    while index < length:
        if source.startswith("//", index):
            end = source.find("\n", index)
            end = length if end < 0 else end
            out[index:end] = " " * (end - index)
            index = end
            continue
        if source.startswith("/*", index):
            depth = 1
            cursor = index + 2
            while cursor < length and depth:
                if source.startswith("/*", cursor):
                    depth += 1
                    cursor += 2
                elif source.startswith("*/", cursor):
                    depth -= 1
                    cursor += 2
                else:
                    cursor += 1
            out[index:cursor] = "".join("\n" if char == "\n" else " " for char in source[index:cursor])
            index = cursor
            continue
        raw = re.match(r'(?:br|r)(?P<hashes>#{0,255})"', source[index:])
        if raw:
            terminator = '"' + raw.group("hashes")
            end = source.find(terminator, index + len(raw.group(0)))
            end = length if end < 0 else end + len(terminator)
            out[index:end] = "".join("\n" if char == "\n" else " " for char in source[index:end])
            index = end
            continue
        if source[index] == '"':
            cursor = index + 1
            while cursor < length:
                if source[cursor] == "\\":
                    cursor += 2
                elif source[cursor] == '"':
                    cursor += 1
                    break
                else:
                    cursor += 1
            out[index:cursor] = "".join("\n" if char == "\n" else " " for char in source[index:cursor])
            index = cursor
            continue
        if source[index] == "'":
            char_end = source.find("'", index + 1, min(length, index + 12))
            if char_end >= 0 and "\n" not in source[index:char_end]:
                out[index:char_end + 1] = " " * (char_end + 1 - index)
                index = char_end + 1
                continue
        index += 1
    return "".join(out)


def _closing_brace(masked: str, opening: int) -> int:
    depth = 0
    for position in range(opening, len(masked)):
        if masked[position] == "{":
            depth += 1
        elif masked[position] == "}":
            depth -= 1
            if depth == 0:
                return position + 1
    raise ValueError("unclosed Rust brace")


def _closing_semicolon(masked: str, opening: int) -> int:
    parens = brackets = braces = 0
    for position in range(opening, len(masked)):
        char = masked[position]
        parens += (char == "(") - (char == ")")
        brackets += (char == "[") - (char == "]")
        braces += (char == "{") - (char == "}")
        if char == ";" and parens == brackets == braces == 0:
            return position + 1
    raise ValueError("unterminated Rust declaration")


def _terminator(masked: str, start: int) -> tuple[int, str]:
    parens = brackets = 0
    for position in range(start, len(masked)):
        char = masked[position]
        parens += (char == "(") - (char == ")")
        brackets += (char == "[") - (char == "]")
        if parens == brackets == 0 and char in "{;":
            return position, char
    raise ValueError("unterminated Rust declaration header")


def _attributes_before(source: str, masked: str, start: int) -> int:
    cursor = start
    while True:
        previous = source.rfind("\n", 0, max(0, cursor - 1))
        line_start = previous + 1
        line = masked[line_start:cursor].strip()
        if line.startswith("#[") and line.endswith("]"):
            cursor = line_start
            continue
        return cursor


def _declaration(
    source: str,
    path: str,
    pattern: str,
    kind: str,
    occurrence: int = 0,
    *,
    constant: bool = False,
) -> str:
    masked = _mask(source)
    matches = list(re.finditer(pattern, masked, re.MULTILINE))
    if occurrence >= len(matches):
        raise ValueError(f"{path}: expected {kind}, got {len(matches)}")
    match = matches[occurrence]
    start = _attributes_before(source, masked, match.start())
    if constant:
        return source[start:_closing_semicolon(masked, match.end())]
    opening, terminator = _terminator(masked, match.end())
    end = _closing_brace(masked, opening) if terminator == "{" else _closing_semicolon(masked, opening)
    return source[start:end]


def item(path: str, name: str, occurrence: int = 0) -> str:
    """Return one complete declaration and its outer attributes."""
    source = (ROOT / path).read_text()
    pattern = (
        rf"^(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:unsafe\s+)?(?:async\s+)?"
        rf"(?:extern\s+\"[^\"]+\"\s+)?"
        rf"(?:fn|enum|struct|mod|type)\s+{re.escape(name)}\b"
    )
    masked = _mask(source)
    found = list(re.finditer(pattern, masked, re.MULTILINE))
    if occurrence >= len(found):
        raise ValueError(f"{path}: expected item {name}, got {len(found)}")
    constant = bool(re.match(
        r"^(?:pub(?:\([^)]*\))?\s+)?const\s+(?!fn\b)",
        masked[found[occurrence].start():],
    ))
    return _declaration(source, path, pattern, f"item {name}", occurrence, constant=constant)


def constant(path: str, name: str) -> str:
    """Return one complete constant, including nested expressions."""
    source = (ROOT / path).read_text()
    pattern = rf"^(?:pub(?:\([^)]*\))?\s+)?const\s+{re.escape(name)}\b"
    return _declaration(source, path, pattern, f"constant {name}", constant=True)


def function(path: str, name: str, occurrence: int = 0) -> str:
    """Return one top-level function, including generics and attributes."""
    source = (ROOT / path).read_text()
    pattern = (
        rf"^(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:unsafe\s+)?"
        rf"(?:async\s+)?(?:extern\s+\"[^\"]+\"\s+)?fn\s+{re.escape(name)}\b"
    )
    return _declaration(source, path, pattern, f"function {name}", occurrence)


def block(path_or_source: str, prefix: str, *, is_source: bool = False) -> str:
    """Return a brace-balanced block whose executable prefix matches exactly."""
    source = path_or_source if is_source else (ROOT / path_or_source).read_text()
    masked = _mask(source)
    start = masked.index(prefix)
    opening = masked.index("{", start + len(prefix) - 1)
    return source[start:_closing_brace(masked, opening)]


def between(path: str, start_marker: str, end_marker: str | None = None) -> str:
    """Return an exact marker-delimited region for comments or test fixtures."""
    source = (ROOT / path).read_text()
    start = source.index(start_marker)
    end = len(source) if end_marker is None else source.index(end_marker, start + len(start_marker))
    return source[start:end]


def matching(path: str, pattern: str, *, constant_only: bool = False) -> str:
    """Return all top-level declarations whose masked header matches pattern."""
    source = (ROOT / path).read_text()
    masked = _mask(source)
    expression = re.compile(pattern, re.MULTILINE)
    chunks = []
    for match in expression.finditer(masked):
        if match.start() and source[match.start() - 1] != "\n":
            continue
        start = _attributes_before(source, masked, match.start())
        if constant_only:
            end = _closing_semicolon(masked, match.end())
        else:
            opening, terminator = _terminator(masked, match.end())
            end = _closing_brace(masked, opening) if terminator == "{" else _closing_semicolon(masked, opening)
        chunks.append(source[start:end])
    return "\n".join(chunks)
