//! メインウィンドウの配置計算。座標はすべてクライアント領域の物理ピクセル。

use super::win::{contains, rect, scale};
use windows_sys::Win32::Foundation::{POINT, RECT};

pub const CLIENT_WIDTH: i32 = 440;
pub const CLIENT_HEIGHT: i32 = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Compress,
    Restore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropZone {
    Lossless,
    Lossy,
    Restore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitTarget {
    Tab(Tab),
    Zone(DropZone),
}

pub struct Layout {
    pub tab_compress: RECT,
    pub tab_restore: RECT,
    pub topmost: RECT,
    pub header_line: RECT,

    pub format_label: RECT,
    pub radio_webp: RECT,
    pub radio_jxl: RECT,
    pub format_help: RECT,
    pub compress_all: RECT,
    pub info: RECT,
    pub zone_lossless: RECT,
    pub zone_lossy: RECT,
    pub quality_label: RECT,
    pub quality: RECT,

    pub zone_restore: RECT,
    pub original_label: RECT,
    pub original: RECT,
    pub metadata_label: RECT,
    pub metadata: RECT,

    pub footer: RECT,
    pub progress_bar: RECT,
    pub progress_text: RECT,
    pub status: RECT,
    pub status_busy: RECT,
    pub cancel: RECT,
    pub settings: RECT,
}

impl Layout {
    pub fn new(width: i32, height: i32, dpi: i32) -> Self {
        let s = |v| scale(v, dpi);
        let left = s(12);
        let right = width - s(12);
        let footer_top = height - s(76);
        let zones_bottom = footer_top - s(8);

        let zones_top = s(84);
        let gap = s(8);
        let middle = zones_top + (zones_bottom - zones_top - gap) * 48 / 100;
        let zone_lossy = rect(left, middle + gap, right, zones_bottom);
        let center = width / 2;
        let quality_top = zone_lossy.bottom - s(38);

        let options_top = zones_bottom - s(64);
        let option_row = |index: i32| options_top + index * s(34);
        let option_label = |index| {
            rect(
                left,
                option_row(index),
                left + s(116),
                option_row(index) + s(26),
            )
        };
        let option_combo = |index| {
            rect(
                left + s(120),
                option_row(index),
                right,
                option_row(index) + s(26),
            )
        };

        let row1 = footer_top + s(8);
        let row2 = footer_top + s(38);
        Self {
            tab_compress: rect(left, s(4), left + s(108), s(40)),
            tab_restore: rect(left + s(108), s(4), left + s(224), s(40)),
            topmost: rect(right - s(92), s(8), right, s(34)),
            header_line: rect(0, s(40), width, s(40) + s(1).max(1)),

            format_label: rect(left, s(49), left + s(60), s(75)),
            radio_webp: rect(left + s(62), s(49), left + s(126), s(75)),
            radio_jxl: rect(left + s(130), s(49), left + s(200), s(75)),
            format_help: rect(left + s(200), s(44), left + s(218), s(62)),
            compress_all: rect(right - s(134), s(49), right - s(20), s(75)),
            info: rect(right - s(18), s(44), right, s(62)),
            zone_lossless: rect(left, zones_top, right, middle),
            zone_lossy,
            quality_label: rect(
                center - s(110),
                quality_top,
                center - s(66),
                quality_top + s(26),
            ),
            quality: rect(
                center - s(62),
                quality_top,
                center + s(98),
                quality_top + s(26),
            ),

            zone_restore: rect(left, s(52), right, options_top - s(10)),
            original_label: option_label(0),
            original: option_combo(0),
            metadata_label: option_label(1),
            metadata: option_combo(1),

            footer: rect(0, footer_top, width, height),
            progress_bar: rect(left, row1 + s(4), left + s(120), row1 + s(16)),
            progress_text: rect(left + s(128), row1, right, row1 + s(20)),
            status: rect(left, row2, right - s(36), row2 + s(28)),
            status_busy: rect(left, row2, right - s(104), row2 + s(28)),
            cancel: rect(right - s(98), row2, right - s(36), row2 + s(28)),
            settings: rect(right - s(28), row2, right, row2 + s(28)),
        }
    }

    /// `tab` に表示されているゾーンの領域。別のタブのゾーンなら `None`。
    pub fn zone(&self, zone: DropZone, tab: Tab) -> Option<&RECT> {
        match (tab, zone) {
            (Tab::Compress, DropZone::Lossless) => Some(&self.zone_lossless),
            (Tab::Compress, DropZone::Lossy) => Some(&self.zone_lossy),
            (Tab::Restore, DropZone::Restore) => Some(&self.zone_restore),
            _ => None,
        }
    }

    pub fn hit_test(&self, pt: POINT, active: Tab) -> Option<HitTarget> {
        if contains(&self.tab_compress, pt) {
            Some(HitTarget::Tab(Tab::Compress))
        } else if contains(&self.tab_restore, pt) {
            Some(HitTarget::Tab(Tab::Restore))
        } else {
            [DropZone::Lossless, DropZone::Lossy, DropZone::Restore]
                .into_iter()
                .find(|&zone| self.zone(zone, active).is_some_and(|rc| contains(rc, pt)))
                .map(HitTarget::Zone)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn center(rc: &RECT) -> POINT {
        POINT {
            x: (rc.left + rc.right) / 2,
            y: (rc.top + rc.bottom) / 2,
        }
    }

    fn assert_disjoint(name: &str, rects: &[&RECT], width: i32, height: i32) {
        for (i, a) in rects.iter().enumerate() {
            assert!(a.left < a.right && a.top < a.bottom, "{name}[{i}] が空");
            assert!(
                a.left >= 0 && a.top >= 0 && a.right <= width && a.bottom <= height,
                "{name}[{i}] がはみ出している"
            );
            for (j, b) in rects.iter().enumerate().skip(i + 1) {
                let apart = a.right <= b.left
                    || b.right <= a.left
                    || a.bottom <= b.top
                    || b.bottom <= a.top;
                assert!(apart, "{name}[{i}] と [{j}] が重なっている");
            }
        }
    }

    #[test]
    fn controls_do_not_overlap_at_common_scales() {
        for dpi in [96, 120, 144, 168, 192] {
            let (w, h) = (scale(CLIENT_WIDTH, dpi), scale(CLIENT_HEIGHT, dpi));
            let l = Layout::new(w, h, dpi);
            let common = [
                &l.header_line,
                &l.tab_compress,
                &l.tab_restore,
                &l.topmost,
                &l.progress_bar,
                &l.progress_text,
                &l.status_busy,
                &l.cancel,
                &l.settings,
            ];
            let compress = [
                &l.format_label,
                &l.radio_webp,
                &l.radio_jxl,
                &l.format_help,
                &l.compress_all,
                &l.info,
                &l.zone_lossless,
                &l.zone_lossy,
            ];
            let restore = [
                &l.zone_restore,
                &l.original_label,
                &l.original,
                &l.metadata_label,
                &l.metadata,
            ];
            assert_disjoint("圧縮", &[&common[..], &compress].concat(), w, h);
            assert_disjoint("復元", &[&common[..], &restore].concat(), w, h);
            assert!(l.quality.bottom < l.zone_lossy.bottom && l.quality.top > l.zone_lossy.top);

            let size = |rc: &RECT| (rc.right - rc.left, rc.bottom - rc.top);
            assert_eq!(size(&l.format_help), size(&l.info));
            for (badge, target) in [(&l.format_help, &l.radio_jxl), (&l.info, &l.compress_all)] {
                assert!(badge.left >= target.right && badge.top < target.top);
            }
        }
    }

    #[test]
    fn hit_test_depends_on_active_tab() {
        let l = Layout::new(CLIENT_WIDTH, CLIENT_HEIGHT, 96);
        let upper = center(&l.zone_lossless);
        assert_eq!(
            l.hit_test(upper, Tab::Compress),
            Some(HitTarget::Zone(DropZone::Lossless))
        );
        assert_eq!(
            l.hit_test(center(&l.zone_lossy), Tab::Compress),
            Some(HitTarget::Zone(DropZone::Lossy))
        );
        assert_eq!(
            l.hit_test(upper, Tab::Restore),
            Some(HitTarget::Zone(DropZone::Restore))
        );
        assert_eq!(
            l.hit_test(center(&l.tab_restore), Tab::Compress),
            Some(HitTarget::Tab(Tab::Restore))
        );
        assert_eq!(l.hit_test(center(&l.status), Tab::Compress), None);
    }
}
