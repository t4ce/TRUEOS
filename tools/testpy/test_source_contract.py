#!/usr/bin/env python3
"""Regression tests for the lexical Rust declaration reader used by host harnesses."""

from pathlib import Path
import tempfile

import source_contract as contract


def main() -> None:
    original = contract.ROOT
    try:
        with tempfile.TemporaryDirectory(prefix="trueos-source-contract-") as temporary:
            root = Path(temporary)
            contract.ROOT = root
            (root / "sample.rs").write_text(r'''// } misleading comment {
/* outer { /* nested } */ still comment */
#[derive(Clone)]
pub(crate) struct Demo {
    label: &'static str,
}

pub(crate) const DATA: &[u8] = &[0; 64];

pub(crate) fn returns_array() -> [u8; 8] {
    let text = "}";
    let raw = r#"{ ignored }"#;
    let _ = (text, raw);
    [0; 8]
}

impl Demo {
    /// Copies a value.
    pub fn label(&self) -> &'static str { self.label }
}
''')
            demo = contract.item("sample.rs", "Demo")
            assert demo.startswith("#[derive(Clone)]")
            assert demo.endswith("}")
            assert "label" in demo
            data = contract.constant("sample.rs", "DATA")
            assert data.endswith("&[0; 64];")
            function = contract.function("sample.rs", "returns_array")
            assert '"}"' in function and 'r#"{ ignored }"#' in function
            assert function.endswith("[0; 8]\n}")
            method = contract.block("sample.rs", "impl Demo {")
            assert "pub fn label" in method
            assert contract.between("sample.rs", "/// Copies", "pub fn label").strip().endswith("/// Copies a value.")
    finally:
        contract.ROOT = original
    print("source contract: comments, raw strings, array types, constants, and blocks parsed structurally")


if __name__ == "__main__":
    main()
