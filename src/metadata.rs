use crate::types::{AppResult, MetadataJsonlRecord};
use std::path::Path;

pub fn upsert_metadata_jsonl(_dir: &Path, _records: &[MetadataJsonlRecord]) -> AppResult<()> {
    todo!()
}
