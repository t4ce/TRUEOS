"""Temporary source-declaration slicer used by older contract harnesses."""


def item(source: str, signature: str) -> str:
    start = source.index(signature)
    position = source.index("{", start) + 1
    depth = 1
    while depth:
        if source[position] == "{":
            depth += 1
        elif source[position] == "}":
            depth -= 1
        position += 1
    return source[start:position]
