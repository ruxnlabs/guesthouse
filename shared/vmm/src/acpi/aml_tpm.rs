// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! ARM64 ACPI `TPM0` (`MSFT0101` TPM 2.0 CRB) DSDT AML builder including TCG Physical Presence
//! Interface (PPI 1.3) and Platform Reset Attack Mitigation `_DSM` methods.
//!
//! Windows `tpm.sys` and `Get-Tpm` query `\_SB.TPM0._DSM` even when no physical presence operation
//! is requested; without `_DSM`, ACPI returns `STATUS_OBJECT_NAME_NOT_FOUND` (`0xC0000034`), which
//! `tpm.sys` logs as a fatal hardware error (Event 15) and `Get-Tpm` surfaces as `0x80284001`.

use super::{
    aml_arg, aml_buffer, aml_device, aml_equal, aml_if, aml_memory32_fixed, aml_method, aml_name_decl,
    aml_package, aml_resource_template, aml_return, aml_string, aml_touuid, aml_unicode, encode_int,
    encode_name_string,
};
use crate::layout::{TPM_CRB_BASE, TPM_CRB_SIZE};

const PPI_UUID: &str = "3dddfaa6-361b-4eb4-a424-8d10089d1653";
const MEMORY_CLEAR_UUID: &str = "376054ed-cc13-4675-901c-4756d7f2d45d";

/// AML `LGreaterOp` (`0x94 TermArg TermArg`).
fn aml_greater(a: &[u8], b: &[u8]) -> Vec<u8> {
    [&[0x94], a, b].concat()
}

/// Builds the ARM64 ACPI `TPM0` (`MSFT0101`) device with `_CRS` and TCG PPI 1.3 `_DSM`.
pub(super) fn build_tpm_device() -> Vec<u8> {
    let crs = aml_resource_template(&[aml_memory32_fixed(true, TPM_CRB_BASE as u32, TPM_CRB_SIZE as u32)]);
    let int = encode_int;
    let name = encode_name_string;
    let (revision, function) = (aml_arg(1), aml_arg(2));
    let on = |n: u64, body: &[Vec<u8>]| aml_if(&aml_equal(&function, &int(n)), body);
    let ret = |n: u64| aml_return(&int(n));

    let physical_presence = [
        on(0, &[aml_return(&aml_buffer(&[0xff, 0x01]))]), // Functions 0..=8
        on(1, &[aml_return(&aml_string("1.3"))]),         // PPI Spec Version 1.3
        on(2, &[ret(1)]),                                 // Submit TPM Operation Request: Not Implemented
        on(
            3,
            &[
                aml_if(&aml_greater(&revision, &int(1)), &[aml_return(&name("PKG3"))]),
                aml_return(&name("PKG2")),
            ],
        ), // Get Pending TPM Operation: None
        on(4, &[ret(2)]),                                 // Platform Action: Reboot
        on(5, &[aml_return(&name("PKG3"))]),              // Return TPM Operation Response: None
        on(6, &[ret(3)]),                                 // Submit Preferred Language: Not Implemented
        on(7, &[ret(1)]),                                 // Submit TPM Operation Request 2: Not Implemented
        on(8, &[ret(0)]),                                 // Get User Confirmation Status: Not Implemented
    ];
    let memory_clear = [
        on(0, &[aml_return(&aml_buffer(&[0x03]))]), // Functions 0 and 1
        on(1, &[ret(0)]),                           // Memory Clear request: Success
    ];

    let dsm = aml_method(
        "_DSM",
        4,
        true,
        &[
            aml_if(&aml_equal(&aml_arg(0), &aml_touuid(PPI_UUID)), &physical_presence),
            aml_if(&aml_equal(&aml_arg(0), &aml_touuid(MEMORY_CLEAR_UUID)), &memory_clear),
            aml_return(&aml_buffer(&[0])),
        ],
    );

    aml_device(
        "TPM0",
        &[
            aml_name_decl("_HID", &aml_string("MSFT0101")),
            aml_name_decl("_CID", &aml_string("MSFT0101")),
            aml_name_decl("_STR", &aml_unicode("TPM 2.0 Device")),
            aml_name_decl("_UID", &int(1)),
            aml_name_decl("_STA", &int(0x0F)),
            aml_name_decl("_CRS", &crs),
            aml_name_decl("PKG2", &aml_package(&[int(0), int(0)])),
            aml_name_decl("PKG3", &aml_package(&[int(0), int(0), int(0)])),
            dsm,
        ],
    )
}
