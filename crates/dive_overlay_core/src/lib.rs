pub mod batch;
pub mod clip_clock;
pub mod csv_data;
pub mod dives;
pub mod error;
pub mod ffprobe;
pub mod import;
pub mod layout;
pub mod lookup;
pub mod merge;
pub mod model;
pub mod overlay;
pub mod pipeline;
pub mod player;
pub mod project;
pub mod settings;
pub mod subtitle;
pub mod sync;
pub mod tools;
mod transparent;
pub mod units;
pub mod yuv;

use std::sync::OnceLock;

pub use error::{CoreError, CoreResult};
pub use model::{ClipJob, DiveSample, Field};

/// The version to show to users. Builds that aren't a release say what they
/// are: the beta workflow passes its commit in `DIVE_OVERLAY_BUILD`.
pub fn version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION.get_or_init(|| {
        let version = env!("CARGO_PKG_VERSION");
        match option_env!("DIVE_OVERLAY_BUILD") {
            Some(build) => format!("{version}-{build}"),
            None => version.to_string(),
        }
    })
}

/// Re-exported so frontends can hold a decoded frame (from `player`)
/// without depending on `image` themselves -- and, more importantly, without
/// risking a second copy of the crate at a different version, which would make
/// that frame a different type than the drawing functions accept.
pub use image::RgbImage;
