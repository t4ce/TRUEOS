#!/usr/bin/env python3
"""USB, I2C, HID, and PS/2 hardware-bus contract cases."""

from testpy_case_suite import run_suite

CASES = {
    "hid-input-queue": "bus_case_hid_input_queue",
    "hid-link-buckets": "bus_case_hid_link_buckets",
    "hid-pointer-group": "bus_case_hid_pointer_group",
    "i2c-pci-admission": "bus_case_i2c_pci_admission",
    "i2c-touchpad-setup": "bus_case_i2c_touchpad_setup",
    "i2c-trackpad": "bus_case_i2c_trackpad",
    "ps2-keyboard": "bus_case_ps2_keyboard",
    "usb-controller-pumps": "bus_case_usb_controller_pumps",
    "usb-dma-backend": "bus_case_usb_dma_backend",
    "usb-dma-transfers": "bus_case_usb_dma_transfers",
    "usb-enumeration": "bus_case_usb_enumeration",
    "usb-heal": "bus_case_usb_heal",
    "usb-hub-context": "bus_case_usb_hub_context",
}

if __name__ == "__main__":
    raise SystemExit(run_suite(CASES, __doc__))
