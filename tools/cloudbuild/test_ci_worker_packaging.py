#!/usr/bin/env python3
"""Actions, worker, selected-app, and packaging contract matrix."""

import contract_github_actions
import contract_kernel_only_ci
import contract_kernel_only_packaging
import contract_per_app_ci
import contract_selected_buildins
import contract_worker
from contract_suite import run


MODULES = (
    contract_github_actions,
    contract_kernel_only_ci,
    contract_per_app_ci,
    contract_selected_buildins,
    contract_kernel_only_packaging,
    contract_worker,
)


def main() -> None:
    run("CI/worker/packaging", MODULES)


if __name__ == "__main__":
    main()
