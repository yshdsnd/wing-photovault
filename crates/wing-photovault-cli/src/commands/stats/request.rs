use std::path::{Path, PathBuf};

use wing_photovault_db::StatsFilter;

use crate::cli::{CoverageMetric, StatsArgs, StatsSubcommand};

/// Common filters and display/cache options shared across all `wingpv stats` categories.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct StatsCommonOpts {
    pub(crate) show_percent: bool,
    pub(crate) year: Option<String>,
    pub(crate) camera: Option<String>,
    pub(crate) lens: Option<String>,
    pub(crate) no_cache: bool,
    pub(crate) quiet: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct StorageStatsRequest {
    pub(crate) show_by_domain: bool,
    pub(crate) show_by_format: bool,
    pub(crate) show_coverage: bool,
    pub(crate) coverage_by_bytes: bool,
    pub(crate) export_coverage_svg: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GearStatsRequest {
    pub(crate) show_gear_history: bool,
    pub(crate) show_cost_per_shot: bool,
    pub(crate) split_extenders: bool,
    pub(crate) export_timeline_svg: Option<PathBuf>,
    pub(crate) min_shots: i64,
    pub(crate) exclude_camera: Vec<String>,
}

impl Default for GearStatsRequest {
    fn default() -> Self {
        Self {
            show_gear_history: false,
            show_cost_per_shot: false,
            split_extenders: false,
            export_timeline_svg: None,
            min_shots: 100,
            exclude_camera: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PhotosStatsRequest {
    pub(crate) show_by_year: bool,
    pub(crate) show_focal_dist: bool,
    pub(crate) show_focal_35mm: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum StatsCategory {
    #[default]
    Summary,
    Storage(StorageStatsRequest),
    Gear(GearStatsRequest),
    Photos(PhotosStatsRequest),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct StatsRequest {
    pub(crate) common: StatsCommonOpts,
    pub(crate) category: StatsCategory,
}

impl StatsRequest {
    /// Single conversion entry point from parsed CLI [`StatsArgs`] into a categorized [`StatsRequest`].
    pub(crate) fn from_cli_args(args: StatsArgs, quiet: bool) -> Self {
        let common = StatsCommonOpts {
            show_percent: args.percent,
            year: args.year,
            camera: args.camera,
            lens: args.lens,
            no_cache: args.no_cache,
            quiet,
        };
        let category = match args.subcommand {
            None => StatsCategory::Summary,
            Some(StatsSubcommand::Storage {
                by_domain,
                by_format,
                coverage,
                coverage_metric,
                export_svg,
            }) => {
                let any_selected = by_domain || by_format || coverage || export_svg.is_some();
                StatsCategory::Storage(StorageStatsRequest {
                    show_by_domain: by_domain || !any_selected,
                    show_by_format: by_format || !any_selected,
                    show_coverage: coverage || !any_selected,
                    coverage_by_bytes: matches!(coverage_metric, CoverageMetric::Bytes),
                    export_coverage_svg: export_svg,
                })
            }
            Some(StatsSubcommand::Gear {
                history,
                cost,
                split_extenders,
                export_svg,
                min_shots,
                exclude_camera,
            }) => StatsCategory::Gear(GearStatsRequest {
                show_gear_history: history,
                show_cost_per_shot: cost,
                split_extenders,
                export_timeline_svg: export_svg,
                min_shots,
                exclude_camera,
            }),
            Some(StatsSubcommand::Photos {
                by_year,
                focal,
                focal_35mm,
            }) => {
                let any_selected = by_year || focal || focal_35mm;
                StatsCategory::Photos(PhotosStatsRequest {
                    show_by_year: by_year || !any_selected,
                    show_focal_dist: focal || !any_selected,
                    show_focal_35mm: focal_35mm,
                })
            }
        };
        Self { common, category }
    }

    pub(crate) fn to_db_filter(&self) -> StatsFilter {
        StatsFilter {
            year: self.common.year.clone(),
            camera: self.common.camera.clone(),
            lens: self.common.lens.clone(),
            split_extenders: self.split_extenders(),
        }
    }

    pub(crate) fn show_by_domain(&self) -> bool {
        matches!(&self.category, StatsCategory::Storage(s) if s.show_by_domain)
    }

    pub(crate) fn show_by_format(&self) -> bool {
        matches!(&self.category, StatsCategory::Storage(s) if s.show_by_format)
    }

    pub(crate) fn show_by_camera(&self) -> bool {
        matches!(&self.category, StatsCategory::Gear(_))
    }

    pub(crate) fn show_by_lens(&self) -> bool {
        matches!(&self.category, StatsCategory::Gear(_))
    }

    pub(crate) fn show_by_year(&self) -> bool {
        matches!(&self.category, StatsCategory::Photos(p) if p.show_by_year)
    }

    pub(crate) fn show_gear_history(&self) -> bool {
        matches!(&self.category, StatsCategory::Gear(g) if g.show_gear_history)
    }

    pub(crate) fn show_cost_per_shot(&self) -> bool {
        matches!(&self.category, StatsCategory::Gear(g) if g.show_cost_per_shot)
    }

    pub(crate) fn split_extenders(&self) -> bool {
        matches!(&self.category, StatsCategory::Gear(g) if g.split_extenders)
    }

    pub(crate) fn show_focal_dist(&self) -> bool {
        matches!(&self.category, StatsCategory::Photos(p) if p.show_focal_dist)
    }

    pub(crate) fn show_focal_35mm(&self) -> bool {
        matches!(&self.category, StatsCategory::Photos(p) if p.show_focal_35mm)
    }

    pub(crate) fn show_coverage(&self) -> bool {
        matches!(&self.category, StatsCategory::Storage(s) if s.show_coverage)
    }

    pub(crate) fn coverage_by_bytes(&self) -> bool {
        matches!(&self.category, StatsCategory::Storage(s) if s.coverage_by_bytes)
    }

    pub(crate) fn export_coverage_svg(&self) -> Option<&Path> {
        match &self.category {
            StatsCategory::Storage(s) => s.export_coverage_svg.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn export_timeline_svg(&self) -> Option<&Path> {
        match &self.category {
            StatsCategory::Gear(g) => g.export_timeline_svg.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn min_shots(&self) -> i64 {
        match &self.category {
            StatsCategory::Gear(g) => g.min_shots,
            _ => 100,
        }
    }

    pub(crate) fn exclude_camera(&self) -> &[String] {
        match &self.category {
            StatsCategory::Gear(g) => &g.exclude_camera,
            _ => &[],
        }
    }
}
