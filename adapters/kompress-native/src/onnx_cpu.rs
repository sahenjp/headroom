// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 Headroom Contributors
// Adapted from headroomlabs-ai/headroom v0.46.0, af9f752. See ../NOTICE.
// Local change: this adapter only loads Kompress, not the other detectors.

/// `true` if this CPU can run the precompiled ONNX Runtime binary.
///
/// On x86/x86_64 this requires AVX2. On non-x86 targets the AVX2 gate does
/// not apply and this always returns `true`.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub(crate) fn onnx_runtime_supported_by_cpu() -> bool {
    std::is_x86_feature_detected!("avx2")
}

#[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
pub(crate) fn onnx_runtime_supported_by_cpu() -> bool {
    true
}
