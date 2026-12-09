use crate::commands::CommandExecution;
use crate::commands::args::GlobalArgs;
use crate::commands::helpers::{build_engine_config, fail_early};
use crate::output::CommandOutput;
use gehi_core::GehiEngine;

pub async fn exec_doctor(global: &GlobalArgs, warnings: &mut Vec<String>) -> CommandExecution {
    let cfg = match build_engine_config(global, warnings, None, None) {
        Ok(c) => c,
        Err(e) => return fail_early(e, warnings),
    };
    let engine = match GehiEngine::new(cfg) {
        Ok(e) => e,
        Err(e) => return fail_early(e, warnings),
    };

    let res = engine.doctor().await;
    let _ = engine.flush().await;
    let metrics = Some(engine.metrics());

    match res {
        Ok(report) => {
            if !report.healthy {
                warnings.push(
                    "Upstream connectivity or cache health check failed; inspect data.dbroot_error and proxy configuration."
                        .to_owned(),
                );
            }
            if report.gdalwarp_path.is_none() {
                warnings.push(
                    "gdalwarp not found on PATH; default EPSG:4326 GeoTIFF output works, but --crs reprojection requires GDAL."
                        .to_owned(),
                );
            }
            CommandExecution {
                result: Ok(CommandOutput::Doctor(report)),
                warnings: std::mem::take(warnings),
                metrics,
            }
        }
        Err(e) => CommandExecution {
            result: Err(e),
            warnings: std::mem::take(warnings),
            metrics,
        },
    }
}
