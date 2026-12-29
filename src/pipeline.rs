use crate::types::{
    AppResult, BatchSummary, CancelFlag, CompressOptions, IndexOptions, ProgressCallback,
    RestoreOptions, ScanResult,
};
use std::path::PathBuf;

pub fn scan_uncompressed_pngs(_root: &std::path::Path) -> AppResult<ScanResult> {
    todo!()
}

pub fn collect_input_files(_inputs: &[PathBuf]) -> AppResult<Vec<PathBuf>> {
    todo!()
}

pub fn run_compress(
    _inputs: &[PathBuf],
    _options: &CompressOptions,
    _progress: Option<ProgressCallback>,
    _cancel: Option<CancelFlag>,
) -> AppResult<BatchSummary> {
    todo!()
}

pub fn run_restore(
    _inputs: &[PathBuf],
    _options: &RestoreOptions,
    _progress: Option<ProgressCallback>,
    _cancel: Option<CancelFlag>,
) -> AppResult<BatchSummary> {
    todo!()
}

pub fn run_index(
    _inputs: &[PathBuf],
    _options: &IndexOptions,
    _progress: Option<ProgressCallback>,
    _cancel: Option<CancelFlag>,
) -> AppResult<BatchSummary> {
    todo!()
}
