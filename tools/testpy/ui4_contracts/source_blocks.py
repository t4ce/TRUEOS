"""Lexical Rust block reader for UI4 harnesses with in-memory source text."""

from source_contract import block as structural_block


def block(source: str, prefix: str) -> str:
    return structural_block(source, prefix, is_source=True)
