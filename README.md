# VRChatScreenshotCompressor

[![AI Slop](https://narusenia.github.io/ai-slop-badge/badges/ai-slop-mini-clean.svg)](https://narusenia.github.io/ai-slop-badge/)

VRChat のスクリーンショット（PNG）を、撮影メタデータ（XMP・EXIF・ICC・PNG テキストチャンク）およびファイルの作成・更新日時を保持したまま **WebP** または **JPEG XL (`.jxl`)** へ可逆／非可逆圧縮し、必要に応じて **PNG への復元**も行える Windows 10 (1703 以降) / 11 向けシングルバイナリツールです。

<p align="center">
  <img src="docs/screenshot.png" alt="VRChatScreenshotCompressor メイン画面" width="440">
</p>

詳細な設計仕様は [docs/spec.md](docs/spec.md) を参照してください。

## 主な特徴

- **単一実行ファイル完結**: Visual C++ 再頒布可能パッケージ・.NET・WebView2・外部 CLI ツールに依存せず、`VRChatScreenshotCompressor.exe` 1 ファイルのみで動作します。
- **0 VRAM ネイティブ GUI**: Win32 API と GDI のみで描画し、VRChat 起動中でも VRAM を消費しません。Per-Monitor DPI v2 と Windows システムダークモードに自動追従します。
- **2 段階の整理ワークフロー**:
  1. `[全部圧縮する]` または上段ドロップゾーンで未圧縮 PNG を画質劣化ゼロの可逆圧縮（`WebPConfig.exact = 1` を含む RGBA 全バイト完全一致検証付き）。
  2. エクスプローラのサムネイルで目視選別した画像だけを下段の淡赤色ドロップゾーンへドロップして非可逆再圧縮（すでに非可逆の画像は自動スキップ）。
- **ごみ箱からの無劣化 PNG 復元**: `[ PNG に戻す ]` タブでは、同一ドライブのごみ箱内に圧縮前の元 PNG（または中間可逆ファイル）が残っていれば、同一画像照合のうえで無劣化データを優先的に引き上げます。
- **検索用メタデータ索引 (`metadata.jsonl`)**: 各フォルダ直下に `vrc`（`world_id`, `world_name`, `author_id`, `author_name` 等）・`exif`・サイズ情報を JSON Lines 形式で冪等記録します（`[⚙]` 設定ダイアログから切替可能）。

## ビルドと検証の透明性

リリース用バイナリはローカル環境ではなく GitHub Actions（[.github/workflows/release.yml](.github/workflows/release.yml)）上でキャッシュなしのクリーンビルドにより生成され、以下を自動検証したうえで公開されます。

1. `cargo fmt --check` / `cargo clippy --all-targets --locked -- -D warnings` / `cargo test --locked`
2. [scripts/verify-release-binary.ps1](scripts/verify-release-binary.ps1) による PE インポート検証（Windows OS 標準 DLL のみ、外部 DLL 混入なし）およびマニフェスト埋め込み検証
3. `SHA256SUMS.txt` の生成と GitHub Artifact Attestations（`actions/attest-build-provenance`）の付与

ダウンロードした `.exe` は GitHub CLI で次のように来歴検証できます。

```powershell
gh attestation verify VRChatScreenshotCompressor.exe --repo called-d/VRChatScreenshotCompressor
```

## ローカルビルド手順

前提: Rust (`x86_64-pc-windows-msvc`), Visual Studio Build Tools (C++), CMake, Ninja

```powershell
cargo test --locked
cargo build --release --locked
pwsh -File scripts/verify-release-binary.ps1 target/release/VRChatScreenshotCompressor.exe
```

## CLI 実行例

```powershell
# VRChat スクリーンショットフォルダの未圧縮 PNG を一括可逆 WebP 圧縮
VRChatScreenshotCompressor.exe compress --vrc-dir

# 指定フォルダを非可逆 WebP (q=85) へ圧縮
VRChatScreenshotCompressor.exe compress "C:\Pictures\VRChat\2026-12" --lossy --quality 85

# PNG へ復元（ごみ箱に元画像があれば無劣化復元）
VRChatScreenshotCompressor.exe restore "C:\Pictures\VRChat\2026-12\shot.webp"

# 変換せず metadata.jsonl のみ生成・更新
VRChatScreenshotCompressor.exe index --vrc-dir
```
