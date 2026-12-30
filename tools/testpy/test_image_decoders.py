#!/usr/bin/env python3
"""Run the unified PNG and cross-codec adversarial image guardrail."""

from image_hull_policy_cases import main as codec_contracts
from image_png_cases import main as png_reference


def main() -> None:
    codec_contracts()
    png_reference()


if __name__ == "__main__":
    main()
