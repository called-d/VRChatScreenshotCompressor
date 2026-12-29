use crate::types::AppResult;
use std::path::{Path, PathBuf};

pub fn move_to_recycle_bin(_paths: &[PathBuf]) -> AppResult<()> {
    todo!()
}

pub fn find_recycle_candidates(_target_path: &Path) -> AppResult<Vec<PathBuf>> {
    todo!()
}
