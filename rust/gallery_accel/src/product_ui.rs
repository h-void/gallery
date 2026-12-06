//! Native handlers for remaining static-UI product routes (no residual Python).

#[allow(unused_imports)]
use std::collections::HashSet;
#[allow(unused_imports)]
use std::io::{self, Read, Seek, SeekFrom};
#[allow(unused_imports)]
use std::path::{Path, PathBuf};
#[allow(unused_imports)]
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

#[allow(unused_imports)]
use anyhow::{anyhow, Result};
#[allow(unused_imports)]
use rusqlite::{params, Connection, OptionalExtension};
#[allow(unused_imports)]
use serde_json::{json, Value};

#[allow(unused_imports)]
use crate::media_roots::MediaRoots;
#[allow(unused_imports)]
use crate::operations::operation_history_response;
#[allow(unused_imports)]
use crate::scan_candidates_write::{
    apply_move_candidate_group_item_response_with_roots, apply_move_candidate_response_with_roots,
    mark_move_candidate_new_response, resolve_ambiguous_cluster_as_new_response,
};
#[allow(unused_imports)]
use crate::tags_write::{update_item_tags_by_name_response, update_item_tags_response};

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[path = "product_ui_logs.rs"]
mod logs;
pub use logs::{operation_log_response, read_log_tail, recent_log_errors, LOG_TAIL_MAX_BYTES};

#[path = "product_ui_folders.rs"]
mod folders;
pub(crate) use folders::escape_like;
pub use folders::{
    annotate_folder_response, bundle_items_response, update_folder_tags_by_name_response,
    update_folder_tags_response, BundleItemsPayload, FolderAnnotatePayload,
};

#[path = "product_ui_plans.rs"]
mod plans;
pub use plans::{
    confirm_all_artist_plans, folder_rename_auto_run, reconfirm_plan, unconfirm_all_artist_plans,
    unconfirm_plan,
};

#[path = "product_ui_moves.rs"]
mod moves;
pub use moves::{
    auto_resolve_move_candidates, auto_resolve_move_candidates_with_roots,
    confirm_artist_suggestion, merge_move_candidate_group, merge_move_candidate_group_with_roots,
};

#[path = "product_ui_char_refs.rs"]
mod char_refs;
pub use char_refs::{
    character_references_dir, delete_character_reference, discover_character_reference_candidates,
    embed_manual_reference_image, insert_manual_reference, is_safe_character_reference_path,
    manual_reference_embedding_blocker, rebuild_character_index,
    reference_image_extension_for_bytes, remove_character_reference_images,
    remove_reference_image_file, store_manual_reference_image, verify_all_character_references,
    verify_character_reference, REFERENCE_IMAGE_MAX_BYTES,
};

#[path = "product_ui_char_import.rs"]
mod char_import;
pub use char_import::{
    cancel_character_import_job, cleanup_stale_tag_single_references, get_character_import_job,
    purge_pseudo_tag_single_references, run_idle_character_import_once,
    spawn_character_import_idle_worker, spawn_character_import_job_with_roots,
    start_character_import_job, start_character_import_job_with_roots,
};
use char_import::{
    embed_for_import_with_roots, env_i64, fake_embedding_for_item, fake_import_embedding_enabled,
};
