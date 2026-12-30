"""Shared adversarial page and cell geometries for Edit/Life contracts."""

from dataclasses import dataclass


@dataclass(frozen=True)
class Scenario:
    name: str
    width: int
    height: int
    cell_width: int
    cell_height: int

    @property
    def columns(self) -> int:
        return (self.width + self.cell_width - 1) // self.cell_width

    @property
    def rows(self) -> int:
        return (self.height + self.cell_height - 1) // self.cell_height

    @property
    def grid_width(self) -> int:
        return self.columns * 6

    @property
    def grid_height(self) -> int:
        return self.rows * 11


EDIT_LIFE_SCENARIOS = (
    Scenario("one-pixel", 1, 1, 6, 11),
    Scenario("prime-cells", 2, 2, 7, 13),
    Scenario("prime-viewport", 1699, 799, 17, 31),
    Scenario("simd16-tail", 2560, 31, 17, 31),
    Scenario("max-page-small-cells", 4096, 2160, 17, 31),
    Scenario("max-page-max-cells", 4096, 2160, 256, 256),
)

INVALID_SCENARIOS = (
    Scenario("zero-width", 0, 1, 6, 11),
    Scenario("zero-height", 1, 0, 6, 11),
    Scenario("cell-too-narrow", 100, 100, 5, 11),
    Scenario("cell-too-wide", 100, 100, 257, 11),
    Scenario("overflow-width", (1 << 32) - 1, 1, 6, 11),
)
