use super::*;
pub(super) fn append_stats_asset_where(
    alias: &str,
    filter: &StatsFilter,
    sql: &mut String,
    binds: &mut Vec<rusqlite::types::Value>,
) {
    if let Some(yr) = &filter.year {
        sql.push_str(&format!(" AND substr({alias}.captured_at, 1, 4) = ?"));
        binds.push(yr.clone().into());
    }
    if let Some(cam) = &filter.camera {
        sql.push_str(&format!(
            " AND LOWER(COALESCE({alias}.camera_model, '')) LIKE LOWER(?)"
        ));
        binds.push(format!("%{cam}%").into());
    }
    if let Some(lens) = &filter.lens {
        sql.push_str(&format!(
            " AND LOWER(COALESCE({alias}.lens_model, '')) LIKE LOWER(?)"
        ));
        binds.push(format!("%{lens}%").into());
    }
}
