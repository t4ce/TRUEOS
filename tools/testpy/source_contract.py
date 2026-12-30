"""Read production Rust declarations for isolated host contract tests."""

from pathlib import Path
import re


ROOT = Path(__file__).resolve().parents[2]


def item(path: str, name: str) -> str:
    """Return one complete top-level declaration and its attributes."""
    source = (ROOT / path).read_text()
    declarations = list(
        re.finditer(
            rf"^(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?"
            rf"(?:fn|enum|struct|mod)\s+{re.escape(name)}\b",
            source,
            re.MULTILINE,
        )
    )
    if len(declarations) != 1:
        raise ValueError(f"{path}: expected one item {name}, got {len(declarations)}")
    start = declarations[0].start()
    attributes = re.search(r"(?:^#\[[^\n]*\]\n)+\Z", source[:start], re.MULTILINE)
    if attributes:
        start = attributes.start()
    ending = re.search(r"^}\s*\n", source[declarations[0].end() :], re.MULTILINE)
    if not ending:
        raise ValueError(f"{path}: no top-level closing brace for {name}")
    end = declarations[0].end() + ending.end()
    return source[start:end]


def constant(path: str, name: str) -> str:
    """Return one complete top-level constant, including its type and value."""
    source = (ROOT / path).read_text()
    matches = list(
        re.finditer(
            rf"^(?:pub(?:\([^)]*\))?\s+)?const\s+{re.escape(name)}\b.*?;$",
            source,
            re.MULTILINE | re.DOTALL,
        )
    )
    if len(matches) != 1:
        raise ValueError(f"{path}: expected one constant {name}, got {len(matches)}")
    return matches[0].group()
