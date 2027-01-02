// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What `libkosm_host.dylib` counts of the guest's pipelines, for Lens.

use super::Handle;
use guesthouse_helper_mac::lens_log::PipelineCounts;
use std::ffi::c_void;

/// `struct kosm_host_pipeline_counts`.
#[repr(C)]
#[derive(Default)]
pub(super) struct HostPipelineCounts {
    pub(super) queued: u64,
    pub(super) built: u64,
    pub(super) refused: u64,
    pub(super) libraries_refused: u64,
    pub(super) archive_hits: u64,
    pub(super) build_ns: u64,
    pub(super) build_max_ns: u64,
    pub(super) waits: u64,
    pub(super) wait_ns: u64,
    pub(super) wait_max_ns: u64,
    pub(super) archive_open_ns: u64,
}

pub(super) type PipelineCountsFn = unsafe extern "C" fn(*mut c_void, *mut HostPipelineCounts);

/// The guest's pipelines so far. Only until the dylib stops, which [`detach_pipelines`](crate::lens::LensHandle::detach_pipelines) comes before.
pub(super) fn pipelines_of(host: &Handle, counts: PipelineCountsFn) -> PipelineCounts {
    let mut of_host = HostPipelineCounts::default();
    // SAFETY: `host` is the running dylib's, and `of_host` has the fields that kosm_host.h names.
    unsafe { counts(host.0, &mut of_host) };
    PipelineCounts {
        queued: of_host.queued,
        built: of_host.built,
        refused: of_host.refused,
        libraries_refused: of_host.libraries_refused,
        archive_hits: of_host.archive_hits,
        build_ns: of_host.build_ns,
        build_max_ns: of_host.build_max_ns,
        waits: of_host.waits,
        wait_ns: of_host.wait_ns,
        wait_max_ns: of_host.wait_max_ns,
        archive_open_ns: of_host.archive_open_ns,
    }
}
