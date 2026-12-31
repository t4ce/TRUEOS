#!/usr/bin/env python3
"""RDP, SSH, Cry, remote-input, and frontend-session boundary cases."""

from testpy_case_suite import run_suite

CASES = {
    "cry-finger": "remote_case_cry_finger",
    "cry-finger-menu": "remote_case_cry_finger_menu",
    "cry-frontend-identity": "remote_case_cry_frontend_identity",
    "rdp-ssh-channel": "remote_case_rdp_ssh_channel",
    "rdp-ssh-media": "remote_case_rdp_ssh_media",
    "rdp-stream-lifecycle": "remote_case_rdp_stream_lifecycle",
    "remote-input-combo": "remote_case_remote_input_combo",
    "remote-input-session": "remote_case_remote_input_session",
    "ssh-rdp-input": "remote_case_ssh_rdp_input",
    "ssh-scheduling": "remote_case_ssh_scheduling",
}

if __name__ == "__main__":
    raise SystemExit(run_suite(CASES, __doc__))
