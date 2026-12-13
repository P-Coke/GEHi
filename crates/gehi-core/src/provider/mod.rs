pub mod wayback;

pub use wayback::{
    EPSG_3857_GEO_KEY_DIRECTORY, GeoCrs, WAYBACK_CONFIG_URL, WAYBACK_MAX_ZOOM,
    WAYBACK_TILEMAP_BASE_URL, WEB_MERCATOR_HALF_WORLD, WEB_MERCATOR_MAX_LAT,
    WEB_MERCATOR_WORLD_SPAN, WaybackClient, WaybackDateCoverage, WaybackDownloadOptions,
    WaybackDownloadReport, WaybackPlanReport, WaybackRasterBuffer, WaybackRelease, WaybackTile,
    WaybackTileQuery, aoi_to_xyz_tiles, epsg3857_to_lon_lat, lon_lat_to_epsg3857, lon_lat_to_xyz,
    parse_wayback_config_json, select_wayback_release, write_wayback_geotiff,
    xyz_to_epsg3857_bounds, xyz_to_wgs84_bounds,
};

use crate::error::{GehiError, Result};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Supported historical imagery providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImagerySource {
    #[default]
    Google,
    Wayback,
    All,
}

impl fmt::Display for ImagerySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Google => f.write_str("google"),
            Self::Wayback => f.write_str("wayback"),
            Self::All => f.write_str("all"),
        }
    }
}

impl FromStr for ImagerySource {
    type Err = GehiError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "google" | "google_earth" | "ge" | "keyhole" => Ok(Self::Google),
            "wayback" | "esri_wayback" | "esri" => Ok(Self::Wayback),
            "all" | "both" => Ok(Self::All),
            other => Err(GehiError::invalid_input(format!(
                "Unknown imagery source '{other}'; expected 'google', 'wayback', or 'all'"
            ))),
        }
    }
}
