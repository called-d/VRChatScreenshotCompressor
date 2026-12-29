use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use thiserror::Error;

pub type ProgressCallback = Arc<dyn Fn(FileProgressEvent) + Send + Sync>;
pub type CancelFlag = Arc<AtomicBool>;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("PNG error: {0}")]
    Png(String),
    #[error("WebP error: {0}")]
    WebP(String),
    #[error("JPEG XL error: {0}")]
    Jxl(String),
    #[error("Metadata error: {0}")]
    Metadata(String),
    #[error("Verification failed: {0}")]
    Verification(String),
    #[error("Recycle Bin error: {0}")]
    RecycleBin(String),
    #[error("Config error: {0}")]
    Config(String),
    #[error("Unsupported format or image: {0}")]
    Unsupported(String),
    #[error("Cancelled")]
    Cancelled,
}

pub type AppResult<T> = Result<T, AppError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    WebP,
    Jxl,
}

impl OutputFormat {
    pub fn extension(self) -> &'static str {
        match self {
            OutputFormat::WebP => "webp",
            OutputFormat::Jxl => "jxl",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            OutputFormat::WebP => "WebP",
            OutputFormat::Jxl => "JPEG XL",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompressionMode {
    Lossless,
    Lossy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OriginalFileAction {
    Trash,
    Keep,
    Delete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageEncodingKind {
    Png,
    WebPLossless,
    WebPLossy,
    JxlLossless,
    JxlLossy,
}

impl ImageEncodingKind {
    pub fn is_lossy(self) -> bool {
        matches!(
            self,
            ImageEncodingKind::WebPLossy | ImageEncodingKind::JxlLossy
        )
    }

    pub fn is_lossless_compressed(self) -> bool {
        matches!(
            self,
            ImageEncodingKind::WebPLossless | ImageEncodingKind::JxlLossless
        )
    }

    pub fn format_str(self) -> &'static str {
        match self {
            ImageEncodingKind::Png => "png",
            ImageEncodingKind::WebPLossless | ImageEncodingKind::WebPLossy => "webp",
            ImageEncodingKind::JxlLossless | ImageEncodingKind::JxlLossy => "jxl",
        }
    }
}

/// 8-bit RGBA decoded image representation used for encoding and bit-exact verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    /// Tightly packed RGBA8 buffer (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
    /// True if the source image had an alpha channel (or non-opaque pixels).
    pub has_alpha: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PngTextKind {
    Text,
    Ztxt,
    Itxt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PngTextChunk {
    pub kind: PngTextKind,
    pub keyword: String,
    pub text: String,
    #[serde(default)]
    pub compression_flag: u8,
    #[serde(default)]
    pub compression_method: u8,
    #[serde(default)]
    pub language_tag: String,
    #[serde(default)]
    pub translated_keyword: String,
}

/// Container-neutral metadata carried across PNG / WebP / JPEG XL.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageMetadata {
    /// Raw UTF-8 XMP XML packet (`XML:com.adobe.xmp` / `XMP ` / `xml `).
    pub xmp: Option<Vec<u8>>,
    /// Raw TIFF EXIF payload (without JXL's 4-byte offset header).
    pub exif: Option<Vec<u8>>,
    /// Raw ICC profile bytes.
    pub icc_profile: Option<Vec<u8>>,
    /// Non-XMP PNG text chunks (e.g. VRCX `Description`).
    pub png_text_chunks: Vec<PngTextChunk>,
    /// Lowercase hex SHA-256 of the initial uncompressed PNG file.
    pub orig_sha256: Option<String>,
}

/// Payload stored inside custom WebP `vrcT` chunk and JXL `uuid` box.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VrcCustomPayload {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orig_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub png_text_chunks: Vec<PngTextChunk>,
}

impl VrcCustomPayload {
    pub const CURRENT_VERSION: u32 = 1;

    pub fn is_empty(&self) -> bool {
        self.orig_sha256.is_none() && self.png_text_chunks.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VrcMetadataRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub world_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub world_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator_tool: Option<String>,
}

impl VrcMetadataRecord {
    pub fn is_empty(&self) -> bool {
        self.world_id.is_none()
            && self.world_name.is_none()
            && self.author_id.is_none()
            && self.author_name.is_none()
            && self.creator_tool.is_none()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExifMetadataRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focal_length_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub f_number: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_time_original: Option<String>,
}

impl ExifMetadataRecord {
    pub fn is_empty(&self) -> bool {
        self.focal_length_mm.is_none()
            && self.f_number.is_none()
            && self.date_time_original.is_none()
    }
}

/// Single line record in per-directory `metadata.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetadataJsonlRecord {
    pub stem: String,
    pub file: String,
    pub captured_at: String,
    pub width: u32,
    pub height: u32,
    pub format: String,
    pub mode: String,
    pub orig_bytes: u64,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orig_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vrc: Option<VrcMetadataRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exif: Option<ExifMetadataRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub png_text: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone)]
pub struct CompressOptions {
    pub format: OutputFormat,
    pub mode: CompressionMode,
    pub webp_quality: f32,
    pub jxl_distance: f32,
    pub original_action: OriginalFileAction,
    pub write_jsonl: bool,
    pub force: bool,
    pub dry_run: bool,
}

impl Default for CompressOptions {
    fn default() -> Self {
        Self {
            format: OutputFormat::WebP,
            mode: CompressionMode::Lossless,
            webp_quality: 85.0,
            jxl_distance: 1.0,
            original_action: OriginalFileAction::Trash,
            write_jsonl: true,
            force: false,
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RestoreOptions {
    pub original_action: OriginalFileAction,
    pub keep_metadata: bool,
    pub allow_strip_existing_png: bool,
    pub recycle_lookup: bool,
    pub write_jsonl: bool,
    pub dry_run: bool,
}

impl Default for RestoreOptions {
    fn default() -> Self {
        Self {
            original_action: OriginalFileAction::Trash,
            keep_metadata: true,
            allow_strip_existing_png: false,
            recycle_lookup: true,
            write_jsonl: true,
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct IndexOptions {
    pub dry_run: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    AlreadyTargetFormat,
    LossyInputSkipped,
    SizeNotReduced,
    OutputConflict,
    UnsupportedInput,
    DryRun,
}

#[derive(Debug, Clone)]
pub enum FileOutcome {
    Converted {
        input_bytes: u64,
        output_bytes: u64,
        rescued_from_recycle: bool,
    },
    Indexed,
    Skipped {
        reason: SkipReason,
    },
    Failed {
        message: String,
    },
}

#[derive(Debug, Clone)]
pub struct FileProgressEvent {
    pub completed: usize,
    pub total: usize,
    pub current_path: PathBuf,
    pub outcome: FileOutcome,
    pub total_input_bytes: u64,
    pub total_output_bytes: u64,
}

#[derive(Debug, Clone, Default)]
pub struct BatchSummary {
    pub total: usize,
    pub converted: usize,
    pub rescued_from_recycle: usize,
    pub skipped: usize,
    pub failed: usize,
    pub total_input_bytes: u64,
    pub total_output_bytes: u64,
    pub errors: Vec<(PathBuf, String)>,
    pub warnings: Vec<(PathBuf, String)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub output_format: OutputFormat,
    pub webp_lossy_quality: u8,
    pub jxl_lossy_distance: f32,
    pub compress_replace_original: bool,
    pub restore_replace_original: bool,
    pub restore_keep_metadata: bool,
    pub write_metadata_jsonl: bool,
    pub vrc_dir_override: Option<PathBuf>,
    pub always_on_top: bool,
    pub window_position: Option<(i32, i32)>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            output_format: OutputFormat::WebP,
            webp_lossy_quality: 85,
            jxl_lossy_distance: 1.0,
            compress_replace_original: true,
            restore_replace_original: true,
            restore_keep_metadata: true,
            write_metadata_jsonl: true,
            vrc_dir_override: None,
            always_on_top: false,
            window_position: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScanResult {
    pub files: Vec<PathBuf>,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DragFileCounts {
    pub png: usize,
    pub webp: usize,
    pub jxl: usize,
    /// 配下の列挙に失敗した件数。枚数には列挙できたファイルだけを計上する。
    pub warning_count: usize,
}

impl DragFileCounts {
    pub fn total(self) -> usize {
        self.png + self.webp + self.jxl
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderSummary {
    /// ルートからの相対ディレクトリ表記（ルート直下は空文字列）。
    pub relative_path: String,
    pub count: usize,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderScanSummary {
    pub root: PathBuf,
    pub total_files: usize,
    pub total_bytes: u64,
    pub folders: Vec<FolderSummary>,
    /// 配下の列挙またはファイル情報の取得に失敗した件数。
    pub warning_count: usize,
}
