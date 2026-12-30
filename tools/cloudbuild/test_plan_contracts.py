#!/usr/bin/env python3
"""Plan, selection, action-pin, identity, and sizing contract matrix."""

import contract_build_plan
import contract_identity
import contract_per_app_plan
import contract_selected_startup
import contract_size_estimates
from contract_suite import run


MODULES = (
    contract_build_plan,
    contract_per_app_plan,
    contract_selected_startup,
    contract_size_estimates,
    contract_identity,
)


def main() -> None:
    run("plan", MODULES)


if __name__ == "__main__":
    main()
