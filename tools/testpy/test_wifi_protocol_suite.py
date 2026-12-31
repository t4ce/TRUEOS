#!/usr/bin/env python3
"""AX201, Wi-Fi transport, association, credential, and diagnostic cases."""

from testpy_case_suite import run_suite

CASES = {
    "ax201-mvm": "wifi_case_ax201_mvm",
    "ax201-station": "wifi_case_ax201_station",
    "ax201-transport": "wifi_case_ax201_transport",
    "ax201-wpa2": "wifi_case_ax201_wpa2",
    "wifi-autoconnect": "wifi_case_wifi_autoconnect",
    "wifi-boot": "wifi_case_wifi_boot",
    "wifi-bridge": "wifi_case_wifi_bridge",
    "wifi-credentials-build": "wifi_case_wifi_credentials_build",
    "wifi-diag": "wifi_case_wifi_diag",
}

if __name__ == "__main__":
    raise SystemExit(run_suite(CASES, __doc__))
