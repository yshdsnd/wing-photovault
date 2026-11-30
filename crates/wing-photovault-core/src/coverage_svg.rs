use std::fmt::Write as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CoverageSvgMetric {
    /// Width proportional to unique content (file) count (default for photo management).
    #[default]
    Count,
    /// Width proportional to unique content byte size.
    Bytes,
}

impl CoverageSvgMetric {
    pub fn label_ja(self) -> &'static str {
        match self {
            Self::Count => "ファイル数基準",
            Self::Bytes => "容量基準",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CoverageSvgStorage {
    pub storage_id: String,
    pub tier: String,
    pub media_type: String,
    pub priority: i32,
    pub is_backup: bool,
    pub present_contents: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct CoverageSvgSegment {
    /// Canonical list of storage IDs that hold a present copy of these contents.
    pub storage_ids: Vec<String>,
    pub content_count: u64,
    pub total_bytes: u64,
    pub has_backup: bool,
    pub backup_domains: u64,
    /// Number of non-backup storages holding these contents (>= 2 means local overlap).
    pub local_copy_count: u64,
}

#[derive(Debug, Clone, Default)]
pub struct CoverageSvgInput {
    pub title: String,
    pub subtitle: String,
    pub metric: CoverageSvgMetric,
    pub total_contents: u64,
    pub total_bytes: u64,
    pub backed_up_contents: u64,
    pub backed_up_bytes: u64,
    pub backed_up_2plus_contents: u64,
    pub unbacked_contents: u64,
    pub unbacked_bytes: u64,
    pub local_overlap_contents: u64,
    pub local_overlap_bytes: u64,
    pub storages: Vec<CoverageSvgStorage>,
    pub segments: Vec<CoverageSvgSegment>,
}

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx + 1 < UNITS.len() {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else {
        format!("{val:.2} {}", UNITS[idx])
    }
}

fn format_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn pct(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        (part as f64 / total as f64) * 100.0
    }
}

/// Allocate horizontal pixel widths proportionally to `weights`, enforcing a minimum readable width
/// for non-zero segments while fitting exactly into `usable_w`.
fn compute_segment_widths(weights: &[u64], usable_w: f64, min_w: f64) -> Vec<f64> {
    if weights.is_empty() || usable_w <= 0.0 {
        return Vec::new();
    }
    let n = weights.len();
    let total: f64 = weights.iter().map(|&w| w.max(1) as f64).sum();
    let eff_min = min_w.min(usable_w / (n as f64));

    let mut widths: Vec<f64> = weights
        .iter()
        .map(|&w| ((w.max(1) as f64) / total) * usable_w)
        .collect();

    // Clamp small segments up to eff_min and proportionally trim larger segments so total == usable_w.
    let mut deficit = 0.0f64;
    let mut surplus = 0.0f64;
    for w in &mut widths {
        if *w < eff_min {
            deficit += eff_min - *w;
            *w = eff_min;
        } else {
            surplus += *w - eff_min;
        }
    }
    if deficit > 0.0 && surplus > 0.0 {
        let scale = ((surplus - deficit).max(0.0)) / surplus;
        for w in &mut widths {
            if *w > eff_min {
                *w = eff_min + (*w - eff_min) * scale;
            }
        }
    }
    widths
}

/// Render a standalone SVG Storage Coverage & Overlap Ribbon Diagram.
///
/// Layout:
/// - Rows: storages (backup storages on top, then hot -> warm -> archive -> inbox).
/// - Columns: unique-content equivalence classes (which storages hold a copy).
/// - Left zone: backed-up contents (aligned cleanly under backup rows).
/// - Right zone: unbacked contents highlighted in red, protruding past backup bars.
pub fn render_coverage_svg(input: &CoverageSvgInput) -> String {
    let svg_w: f64 = 1280.0;
    let pad_x: f64 = 28.0;
    let label_w: f64 = 250.0;
    let right_pad: f64 = 28.0;
    let header_h: f64 = 92.0;
    let row_h: f64 = 48.0;
    let row_gap: f64 = 12.0;
    let footer_h: f64 = 96.0;
    let seg_gap: f64 = 2.0;
    let zone_gap: f64 = 8.0;

    let n_rows = input.storages.len().max(1);
    let body_h = (n_rows as f64) * row_h + ((n_rows.saturating_sub(1)) as f64) * row_gap;
    let svg_h = header_h + body_h + footer_h;

    let chart_x = pad_x + label_w;
    let chart_w = svg_w - chart_x - right_pad;

    let mut out = String::with_capacity(16 * 1024);
    let _ = writeln!(
        out,
        r##"<?xml version="1.0" encoding="UTF-8"?>
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {svg_w:.0} {svg_h:.0}" width="{svg_w:.0}" height="{svg_h:.0}" font-family="system-ui, -apple-system, 'Segoe UI', 'Yu Gothic UI', 'Meiryo', sans-serif">
  <defs>
    <style>
      .title {{ font-size: 20px; font-weight: 700; fill: #0f172a; }}
      .subtitle {{ font-size: 12.5px; fill: #475569; }}
      .storage-name {{ font-size: 14px; font-weight: 600; fill: #0f172a; }}
      .storage-meta {{ font-size: 11px; fill: #64748b; }}
      .seg-label {{ font-size: 11px; font-weight: 600; fill: #ffffff; pointer-events: none; }}
      .legend {{ font-size: 12px; fill: #334155; }}
      .kpi {{ font-size: 12px; font-weight: 600; fill: #0f172a; }}
      .cell:hover {{ opacity: 0.85; }}
    </style>
  </defs>
  <rect x="0" y="0" width="{svg_w:.0}" height="{svg_h:.0}" fill="#ffffff" />
  <rect x="0" y="0" width="{svg_w:.0}" height="74" fill="#f8fafc" />
  <line x1="0" y1="74" x2="{svg_w:.0}" y2="74" stroke="#e2e8f0" stroke-width="1" />"##
    );

    let title = if input.title.is_empty() {
        "WING PhotoVault — Storage Coverage & Overlap Map"
    } else {
        input.title.as_str()
    };
    let backed_pct = pct(input.backed_up_contents, input.total_contents);
    let d2_pct = pct(input.backed_up_2plus_contents, input.total_contents);
    let default_sub = format!(
        "{} | Unique Contents: {} ({}) | Backed-up: {:.1}% | 2+ Domains: {:.1}% | Local Overlap: {} | Unbacked: {}",
        input.metric.label_ja(),
        format_count(input.total_contents),
        format_bytes(input.total_bytes),
        backed_pct,
        d2_pct,
        format_count(input.local_overlap_contents),
        format_count(input.unbacked_contents),
    );
    let subtitle = if input.subtitle.is_empty() {
        default_sub.as_str()
    } else {
        input.subtitle.as_str()
    };

    let _ = writeln!(
        out,
        r#"  <text x="{pad_x:.0}" y="32" class="title">{}</text>
  <text x="{pad_x:.0}" y="56" class="subtitle">{}</text>"#,
        escape_xml(title),
        escape_xml(subtitle)
    );

    if input.storages.is_empty() || input.segments.is_empty() {
        let _ = writeln!(
            out,
            r##"  <text x="{:.0}" y="{:.0}" text-anchor="middle" class="subtitle">No present photo contents found in database.</text>
</svg>"##,
            svg_w / 2.0,
            header_h + 30.0
        );
        return out;
    }

    // Partition segments into backed-up (left) and unbacked (right)
    let backed_segs: Vec<&CoverageSvgSegment> =
        input.segments.iter().filter(|s| s.has_backup).collect();
    let unbacked_segs: Vec<&CoverageSvgSegment> =
        input.segments.iter().filter(|s| !s.has_backup).collect();

    let ordered_segs: Vec<&CoverageSvgSegment> = backed_segs
        .iter()
        .copied()
        .chain(unbacked_segs.iter().copied())
        .collect();

    let has_both_zones = !backed_segs.is_empty() && !unbacked_segs.is_empty();
    let total_gaps = (ordered_segs.len().saturating_sub(1) as f64) * seg_gap
        + if has_both_zones { zone_gap } else { 0.0 };
    let usable_w = (chart_w - total_gaps).max(40.0);

    let weights: Vec<u64> = ordered_segs
        .iter()
        .map(|s| match input.metric {
            CoverageSvgMetric::Count => s.content_count,
            CoverageSvgMetric::Bytes => s.total_bytes,
        })
        .collect();
    let widths = compute_segment_widths(&weights, usable_w, 16.0);

    // Precompute X coordinates for each ordered segment
    let mut seg_rects: Vec<(f64, f64, &CoverageSvgSegment)> = Vec::with_capacity(ordered_segs.len());
    let mut cur_x = chart_x;
    for (idx, (&seg, &w)) in ordered_segs.iter().zip(widths.iter()).enumerate() {
        if has_both_zones && idx == backed_segs.len() {
            cur_x += zone_gap;
        }
        seg_rects.push((cur_x, w, seg));
        cur_x += w + seg_gap;
    }

    // Optional subtle vertical divider between backed-up and unbacked zones
    if has_both_zones {
        let split_x = seg_rects[backed_segs.len()].0 - (zone_gap / 2.0) - (seg_gap / 2.0);
        let y_top = header_h - 6.0;
        let y_bot = header_h + body_h + 6.0;
        let _ = writeln!(
            out,
            r##"  <line x1="{split_x:.1}" y1="{y_top:.1}" x2="{split_x:.1}" y2="{y_bot:.1}" stroke="#ef4444" stroke-width="1.5" stroke-dasharray="4,3" />"##
        );
    }

    // Draw each storage row
    for (row_idx, st) in input.storages.iter().enumerate() {
        let y = header_h + (row_idx as f64) * (row_h + row_gap);
        let label_x = chart_x - 14.0;
        let meta_text = format!(
            "{}/{} · {} ({})",
            st.tier,
            st.media_type,
            format_count(st.present_contents),
            format_bytes(st.total_bytes)
        );
        let _ = writeln!(
            out,
            r#"  <text x="{label_x:.1}" y="{:.1}" text-anchor="end" class="storage-name">{}</text>
  <text x="{label_x:.1}" y="{:.1}" text-anchor="end" class="storage-meta">{}</text>"#,
            y + 21.0,
            escape_xml(&st.storage_id),
            y + 38.0,
            escape_xml(&meta_text),
        );

        for &(sx, sw, seg) in &seg_rects {
            let present_here = seg.storage_ids.iter().any(|id| id == &st.storage_id);
            let seg_pct = match input.metric {
                CoverageSvgMetric::Count => pct(seg.content_count, input.total_contents),
                CoverageSvgMetric::Bytes => pct(seg.total_bytes, input.total_bytes),
            };
            let combo = seg.storage_ids.join(" + ");
            let status_note = if !seg.has_backup {
                "未バックアップ (UNBACKED)"
            } else if seg.backup_domains >= 2 {
                "3-2-1 保護済み (2+ Backup Domains)"
            } else if seg.local_copy_count >= 2 {
                "バックアップ済み / ローカル重複あり"
            } else {
                "バックアップ済み"
            };
            let tooltip = format!(
                "{} | 構成: {} | {}件 ({}) [{:.1}%] | {}",
                st.storage_id,
                combo,
                format_count(seg.content_count),
                format_bytes(seg.total_bytes),
                seg_pct,
                status_note
            );

            if present_here {
                let (fill, stroke) = if !seg.has_backup {
                    ("#e53935", "#b71c1c")
                } else if st.is_backup && seg.backup_domains >= 2 {
                    ("#10b981", "#059669")
                } else {
                    ("#38a9e0", "#0284c7")
                };
                let _ = writeln!(
                    out,
                    r#"  <g class="cell"><rect x="{sx:.1}" y="{y:.1}" width="{sw:.1}" height="{row_h:.1}" rx="3" fill="{fill}" stroke="{stroke}" stroke-width="1" /><title>{}</title>"#,
                    escape_xml(&tooltip)
                );

                // Subtle amber top accent bar on non-backup rows when local overlap exists (>= 2 local storages)
                if !st.is_backup && seg.local_copy_count >= 2 {
                    let _ = writeln!(
                        out,
                        r##"    <rect x="{:.1}" y="{:.1}" width="{:.1}" height="4" rx="1" fill="#f59e0b" />"##,
                        sx + 1.0,
                        y + 1.0,
                        (sw - 2.0).max(0.0)
                    );
                }

                // Inline text label when wide enough
                if !seg.has_backup && sw >= 68.0 {
                    let _ = writeln!(
                        out,
                        r#"    <text x="{:.1}" y="{:.1}" text-anchor="middle" class="seg-label">未バックアップ</text>
    <text x="{:.1}" y="{:.1}" text-anchor="middle" class="seg-label">{}</text>"#,
                        sx + sw / 2.0,
                        y + 20.0,
                        sx + sw / 2.0,
                        y + 36.0,
                        escape_xml(&format_count(seg.content_count)),
                    );
                } else if sw >= 54.0 {
                    let inline = match input.metric {
                        CoverageSvgMetric::Count => format_count(seg.content_count),
                        CoverageSvgMetric::Bytes => format_bytes(seg.total_bytes),
                    };
                    let _ = writeln!(
                        out,
                        r#"    <text x="{:.1}" y="{:.1}" text-anchor="middle" class="seg-label">{}</text>"#,
                        sx + sw / 2.0,
                        y + 28.0,
                        escape_xml(&inline),
                    );
                }
                let _ = writeln!(out, "  </g>");
            } else if seg.has_backup {
                // Empty slot in backed-up zone: crisp white box with light-blue outline (matches user's sketch!)
                let _ = writeln!(
                    out,
                    r##"  <g class="cell"><rect x="{sx:.1}" y="{y:.1}" width="{sw:.1}" height="{row_h:.1}" rx="3" fill="#ffffff" stroke="#7dd3fc" stroke-width="1.2" /><title>{} (未配置) | 構成: {} | {}件 ({})</title></g>"##,
                    escape_xml(&st.storage_id),
                    escape_xml(&combo),
                    format_count(seg.content_count),
                    format_bytes(seg.total_bytes),
                );
            } else if !st.is_backup {
                // Non-backup row in unbacked zone where this storage does not hold it: subtle dashed outline
                let _ = writeln!(
                    out,
                    r##"  <g class="cell"><rect x="{sx:.1}" y="{y:.1}" width="{sw:.1}" height="{row_h:.1}" rx="3" fill="#fff5f5" stroke="#fecaca" stroke-width="1" stroke-dasharray="3,2" /><title>{} (未配置 / 未バックアップ領域) | 構成: {} | {}件 ({})</title></g>"##,
                    escape_xml(&st.storage_id),
                    escape_xml(&combo),
                    format_count(seg.content_count),
                    format_bytes(seg.total_bytes),
                );
            }
            // Note: backup rows in the unbacked zone are intentionally left blank so red unbacked blocks
            // visibly protrude to the right of the backup coverage bar!
        }
    }

    // Footer legend
    let fy = header_h + body_h + 26.0;
    let _ = writeln!(
        out,
        r##"  <line x1="{pad_x:.0}" y1="{:.1}" x2="{:.0}" y2="{:.1}" stroke="#e2e8f0" stroke-width="1" />"##,
        fy - 10.0,
        svg_w - right_pad,
        fy - 10.0
    );

    let mut lx = pad_x;
    let legend_items = [
        ("#38a9e0", "#0284c7", "バックアップ済み (Backed-up)"),
        ("#10b981", "#059669", "2+ 障害ドメイン保護 (3-2-1)"),
        ("#f59e0b", "#d97706", "ローカル重複あり (上端バー)"),
        ("#e53935", "#b71c1c", "未バックアップ (Unbacked)"),
        ("#ffffff", "#7dd3fc", "未配置 (Not stored here)"),
    ];
    for (fill, stroke, label) in legend_items {
        let _ = writeln!(
            out,
            r#"  <rect x="{lx:.1}" y="{:.1}" width="14" height="14" rx="2" fill="{fill}" stroke="{stroke}" stroke-width="1.2" />
  <text x="{:.1}" y="{:.1}" class="legend">{}</text>"#,
            fy + 4.0,
            lx + 20.0,
            fy + 15.0,
            escape_xml(label),
        );
        lx += 225.0;
    }

    let _ = writeln!(
        out,
        r#"  <text x="{pad_x:.0}" y="{:.1}" class="subtitle">横軸: ストレージ配置の組み合わせごとの{}（縦に並ぶブロックは同一ファイルの実体重複を表示 / 各ブロックにホバーで詳細表示）</text>
</svg>"#,
        fy + 42.0,
        input.metric.label_ja(),
    );

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_valid_coverage_svg_with_overlap_and_unbacked() {
        let input = CoverageSvgInput {
            title: "Test Coverage".into(),
            subtitle: String::new(),
            metric: CoverageSvgMetric::Count,
            total_contents: 1000,
            total_bytes: 50_000_000_000,
            backed_up_contents: 900,
            backed_up_bytes: 45_000_000_000,
            backed_up_2plus_contents: 0,
            unbacked_contents: 100,
            unbacked_bytes: 5_000_000_000,
            local_overlap_contents: 250,
            local_overlap_bytes: 12_500_000_000,
            storages: vec![
                CoverageSvgStorage {
                    storage_id: "nas_backup_eagle".into(),
                    tier: "backup".into(),
                    media_type: "hdd".into(),
                    priority: 10,
                    is_backup: true,
                    present_contents: 900,
                    total_bytes: 45_000_000_000,
                },
                CoverageSvgStorage {
                    storage_id: "ssd_hot_g".into(),
                    tier: "hot".into(),
                    media_type: "nvme".into(),
                    priority: 100,
                    is_backup: false,
                    present_contents: 250,
                    total_bytes: 12_500_000_000,
                },
                CoverageSvgStorage {
                    storage_id: "hdd_archive_f".into(),
                    tier: "archive".into(),
                    media_type: "hdd".into(),
                    priority: 30,
                    is_backup: false,
                    present_contents: 500,
                    total_bytes: 25_000_000_000,
                },
            ],
            segments: vec![
                CoverageSvgSegment {
                    storage_ids: vec!["nas_backup_eagle".into(), "ssd_hot_g".into()],
                    content_count: 150,
                    total_bytes: 7_500_000_000,
                    has_backup: true,
                    backup_domains: 1,
                    local_copy_count: 1,
                },
                CoverageSvgSegment {
                    storage_ids: vec![
                        "hdd_archive_f".into(),
                        "nas_backup_eagle".into(),
                        "ssd_hot_g".into(),
                    ],
                    content_count: 250,
                    total_bytes: 12_500_000_000,
                    has_backup: true,
                    backup_domains: 1,
                    local_copy_count: 2,
                },
                CoverageSvgSegment {
                    storage_ids: vec!["ssd_hot_g".into()],
                    content_count: 100,
                    total_bytes: 5_000_000_000,
                    has_backup: false,
                    backup_domains: 0,
                    local_copy_count: 1,
                },
            ],
        };

        let svg = render_coverage_svg(&input);
        assert!(svg.starts_with("<?xml version=\"1.0\""));
        assert!(svg.contains("nas_backup_eagle"));
        assert!(svg.contains("#e53935")); // unbacked red
        assert!(svg.contains("#f59e0b")); // local overlap amber strip
        assert!(svg.contains("未バックアップ"));
        assert!(svg.contains("ファイル数基準"));
        assert!(svg.trim_end().ends_with("</svg>"));
    }
}
