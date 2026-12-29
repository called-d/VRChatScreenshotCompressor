use crate::types::{AppResult, DecodedImage, ImageEncodingKind, ImageMetadata};
use std::path::Path;

pub fn probe_image(_path: &Path) -> AppResult<ImageEncodingKind> {
    todo!()
}

pub fn decode_image(_path: &Path) -> AppResult<(DecodedImage, ImageMetadata, ImageEncodingKind)> {
    todo!()
}
