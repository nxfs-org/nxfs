// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Vishal Bagade

//! NXFS engine (docs/v1/). Copy-on-write B-trees with an atomic root
//! switch. `storage` holds only the device layer.

pub mod boot;
pub mod closed_node;
pub mod crypt;
pub mod dataenc;
mod fallible;
pub(crate) use fallible::{try_push, try_vec_from_slice};
pub mod format;
pub mod fs;
pub mod fsck;
pub mod fsck_online;
mod fsck_windows;
/// Fuzz entry points (`test-internals`, hosted only).
#[cfg(all(
    feature = "test-internals",
    not(any(target_os = "none", target_os = "uefi"))
))]
pub mod fuzz_harness;
mod ncache;
pub mod node;
pub mod pool;
#[cfg(any(
    test,
    all(
        feature = "test-internals",
        not(any(target_os = "none", target_os = "uefi"))
    )
))]
mod relink;
pub mod send;
pub(crate) mod sort;
pub mod store;

#[cfg(test)]
mod aged_volume_tests;
#[cfg(test)]
mod alloc_skip2_tests;
#[cfg(test)]
mod alloc_skip_tests;
#[cfg(test)]
mod allocator_locality_tests;
#[cfg(test)]
mod batch_cpu_tests;
#[cfg(test)]
mod boot_same_tests;
#[cfg(test)]
mod boot_tests;
#[cfg(test)]
mod bounded_call_tests;
#[cfg(test)]
mod cache_evict_tests;
#[cfg(test)]
mod clone_range_tests;
#[cfg(test)]
mod closed_node_tests;
#[cfg(test)]
mod crypt_cut_tests;
#[cfg(test)]
mod crypt_damage_tests;
#[cfg(test)]
mod crypt_memory_tests;
#[cfg(test)]
mod crypt_repair_tests;
#[cfg(test)]
mod crypt_secret_tests;
#[cfg(test)]
mod crypt_store_tests;
#[cfg(test)]
mod crypt_tests;
#[cfg(test)]
mod csum_leftover_tests;
#[cfg(test)]
mod dense_tests;
#[cfg(test)]
mod drop_tests;
#[cfg(test)]
mod drop_tree_tests;
#[cfg(test)]
mod enlarge_tests;
#[cfg(test)]
mod extent_item_tests;
#[cfg(test)]
mod faulty_device_tests;
#[cfg(test)]
mod features_tests;
#[cfg(test)]
mod file_layer_tests;
#[cfg(test)]
mod files_tests;
#[cfg(test)]
mod fills_tests;
#[cfg(test)]
mod fsck_gap_tests;
#[cfg(test)]
mod fsck_windows_tests;
#[cfg(test)]
mod fsync_error_tests;
#[cfg(test)]
mod full_commit_tests;
#[cfg(test)]
mod future_tests;
#[cfg(test)]
mod group_commit_tests;
#[cfg(test)]
mod group_numbers_tests;
#[cfg(test)]
mod groups_big_tests;
#[cfg(test)]
mod groups_tests;
#[cfg(test)]
mod hiding_tests;
#[cfg(test)]
mod in_place_tests;
#[cfg(test)]
mod inner_node_tests;
#[cfg(test)]
mod inode_bits_tests;
#[cfg(test)]
mod join_tests;
#[cfg(test)]
mod kept_tests;
#[cfg(test)]
mod later_check_tests;
#[cfg(test)]
mod layout_bench_tests;
#[cfg(test)]
mod locked_beside_tests;
#[cfg(test)]
mod lost_data_tests;
#[cfg(test)]
mod lz4_tests;
#[cfg(test)]
mod marks_tests;
#[cfg(test)]
mod model_ops;
#[cfg(test)]
mod mount_slot_tests;
#[cfg(test)]
mod name_places_tests;
#[cfg(test)]
mod nomem_tests;
#[cfg(test)]
mod numbers_tests;
#[cfg(all(test, feature = "test-internals"))]
mod odd_item_tests;
#[cfg(test)]
mod online_check_tests;
#[cfg(test)]
mod opening_tests;
#[cfg(test)]
mod own_nodes_tests;
#[cfg(test)]
mod pieces_tests;
#[cfg(test)]
mod pointer_tests;
#[cfg(test)]
mod pool_cases_tests;
#[cfg(test)]
mod pool_change_tests;
#[cfg(test)]
mod pool_cut_tests;
#[cfg(test)]
mod pool_fault_tests;
#[cfg(test)]
mod pool_grow_tests;
#[cfg(test)]
mod pool_history_tests;
#[cfg(test)]
mod pool_leaving_tests;
#[cfg(test)]
mod pool_loose_tests;
#[cfg(test)]
mod pool_proof_tests;
#[cfg(test)]
mod pool_raidz_tests;
#[cfg(test)]
mod pool_test_help;
#[cfg(test)]
mod pool_tests;
#[cfg(test)]
mod prealloc_tests;
#[cfg(test)]
mod random_model_tests;
#[cfg(test)]
mod read_run_tests;
#[cfg(all(test, feature = "cli"))]
mod reference_tests;
#[cfg(test)]
mod repair_full_tests;
#[cfg(test)]
mod repair_fuzz_tests;
#[cfg(test)]
mod repair_io_tests;
#[cfg(test)]
mod repair_items_tests;
#[cfg(test)]
mod repair_lost_tests;
#[cfg(test)]
mod repair_stop_tests;
#[cfg(test)]
mod repair_tests;
#[cfg(test)]
mod review10_tests;
#[cfg(test)]
mod review11_tests;
#[cfg(test)]
mod review12_tests;
#[cfg(test)]
mod review1_tests;
#[cfg(test)]
mod review3_tests;
#[cfg(test)]
mod review4_tests;
#[cfg(test)]
mod review5_tests;
#[cfg(test)]
mod review6_tests;
#[cfg(test)]
mod review7_tests;
#[cfg(test)]
mod review8_tests;
#[cfg(test)]
mod review9_tests;
#[cfg(test)]
mod review_pool_tests;
#[cfg(test)]
mod review_repair_tests;
#[cfg(test)]
mod root_pointer_tests;
#[cfg(test)]
mod salvage_tests;
#[cfg(test)]
mod savepoint_tests;
#[cfg(test)]
mod second_engine_tests;
#[cfg(test)]
mod send_tests;
#[cfg(test)]
mod shared_read_tests;
#[cfg(test)]
mod snapshot_tests;
#[cfg(test)]
mod space_calls_tests;
#[cfg(test)]
mod space_model;
#[cfg(test)]
mod space_model_tests;
#[cfg(test)]
mod space_tests;
#[cfg(test)]
mod space_worst_tests;
#[cfg(all(test, target_os = "linux"))]
mod stack_budget_tests;
#[cfg(test)]
mod stream_tests;
#[cfg(all(test, feature = "test-internals"))]
mod subvol_bits_tests;
#[cfg(test)]
mod trim_tests;
#[cfg(test)]
mod unnamed_tests;
#[cfg(test)]
mod view_tests;
#[cfg(test)]
mod volsize_tests;
#[cfg(test)]
pub(crate) mod windows_tests;
#[cfg(test)]
mod write_run_tests;
#[cfg(test)]
mod xattr_tests;

/// Remount helper shared by test modules.
#[cfg(test)]
pub(crate) fn audit5_remount(
    v: fs::Volume<crate::storage::MemoryDisk>,
) -> fs::Volume<crate::storage::MemoryDisk> {
    fs::Volume::mount(v.into_dev(), false, (5000, 0)).unwrap()
}
#[cfg(test)]
mod crash_tests;
#[cfg(test)]
mod flags_tests;
#[cfg(test)]
mod fs_tests;
#[cfg(all(test, feature = "test-internals"))]
mod fuzz_harness_tests;
#[cfg(test)]
mod heap_repro_tests;
#[cfg(all(test, feature = "test-internals"))]
mod inline_tests;
#[cfg(all(test, feature = "test-internals"))]
mod remount_fallback_tests;
#[cfg(all(test, feature = "test-internals"))]
mod review2_tests;
#[cfg(test)]
mod tests;
#[cfg(all(test, feature = "test-internals"))]
mod write_split_tests;
