use std::path::PathBuf;

use chrono::{DateTime, Utc};

use crate::ffprobe::Rotation;
use crate::units::UnitSystem;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct DiveSample {
    pub elapsed_sec: f64,
    pub depth_m: Option<f64>,
    pub temp_c: Option<f64>,
    pub pressure_bar: Option<f64>,
    pub heart_rate: Option<f64>,
    pub deco: Option<Deco>,
    /// The gas breathed from here on.
    pub gas: Option<Gas>,
}

/// What the dive computer said about decompression.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Deco {
    /// How long the diver could stay without needing a stop.
    NoStop { sec: f64 },
    /// The next stop, and for how long if that was logged.
    Stop { depth_m: f64, sec: Option<f64> },
}

impl Deco {
    fn describe(self, units: UnitSystem) -> String {
        match self {
            Deco::NoStop { sec } => format!("NDL: {:.0} min", (sec / 60.0).floor()),
            Deco::Stop { depth_m, sec } => {
                let (depth, unit) = units.depth(depth_m);
                let depth = depth.trim_end_matches(".0");
                let time = sec.map_or(String::new(), |sec| format!(", {:.0} min", (sec / 60.0).ceil()));
                format!("Deco: {depth} {unit}{time}")
            }
        }
    }
}

/// A breathing gas, in percent. The rest is nitrogen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gas {
    pub oxygen: u8,
    pub helium: u8,
}

impl Gas {
    pub const AIR: Gas = Gas { oxygen: 21, helium: 0 };

    /// From fractions of 1, unless they can't be a breathing gas.
    pub fn from_fractions(oxygen: f64, helium: f64) -> Option<Gas> {
        let possible = oxygen > 0.0 && helium >= 0.0 && oxygen + helium <= 1.005;
        possible.then(|| Gas {
            oxygen: (oxygen * 100.0).round() as u8,
            helium: (helium * 100.0).round() as u8,
        })
    }

    fn describe(self) -> String {
        let name = match self {
            Gas::AIR => "Air".to_string(),
            Gas { oxygen: 100, .. } => "Oxygen".to_string(),
            Gas { oxygen, helium: 0 } => format!("Nitrox {oxygen}"),
            Gas { oxygen, helium } => format!("Trimix {oxygen}/{helium}"),
        };
        format!("Gas: {name}")
    }
}

/// One clip to process.
///
/// The sync point reaches this struct already resolved: `dive_start_sec` is
/// the dive-elapsed time at the clip's video second zero, so a frame at
/// video second `s` shows dive time `dive_start_sec + s`. The frontends take
/// the pair a diver can actually observe -- a video second they scrubbed to,
/// and the dive time they read off the computer in that frame -- and subtract
/// one from the other at the boundary. Storing the pair here instead invites
/// code to clamp or adjust one half alone, which moves the clip.
#[derive(Debug, Clone)]
pub struct ClipJob {
    pub video_path: PathBuf,
    pub output_path: PathBuf,
    pub dive_start_sec: f64,
    pub video_start_utc: Option<DateTime<Utc>>,
    /// How to turn the recorded picture. `None` does what the file says.
    pub rotation: Option<Rotation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Field {
    Time,
    Depth,
    Temp,
    Pressure,
    Hr,
    /// The deepest point so far.
    MaxDepth,
    /// The average depth so far.
    MeanDepth,
    /// How fast the diver goes up or down.
    Rate,
    Deco,
    Gas,
}

/// Sorted to match the original Python's `sorted(allowed)` in error messages.
pub const ALLOWED_FIELD_NAMES: [&str; 10] = [
    "deco",
    "depth",
    "gas",
    "hr",
    "maxdepth",
    "meandepth",
    "pressure",
    "rate",
    "temp",
    "time",
];

/// Every field, in display order.
pub const FIELDS: [Field; 10] = [
    Field::Time,
    Field::Depth,
    Field::MaxDepth,
    Field::MeanDepth,
    Field::Rate,
    Field::Temp,
    Field::Pressure,
    Field::Deco,
    Field::Gas,
    Field::Hr,
];

/// What is shown unless the user chose otherwise.
pub const DEFAULT_FIELDS: [Field; 5] = [Field::Time, Field::Depth, Field::Temp, Field::Pressure, Field::Hr];

impl Field {
    pub fn parse(s: &str) -> Option<Field> {
        match s {
            "time" => Some(Field::Time),
            "depth" => Some(Field::Depth),
            "temp" => Some(Field::Temp),
            "pressure" => Some(Field::Pressure),
            "hr" => Some(Field::Hr),
            "maxdepth" => Some(Field::MaxDepth),
            "meandepth" => Some(Field::MeanDepth),
            "rate" => Some(Field::Rate),
            "deco" => Some(Field::Deco),
            "gas" => Some(Field::Gas),
            _ => None,
        }
    }

    /// For menus; the overlay itself uses shorter names.
    pub fn label(self) -> &'static str {
        match self {
            Field::Time => "Dive time",
            Field::Depth => "Depth",
            Field::Temp => "Temperature",
            Field::Pressure => "Tank pressure",
            Field::Hr => "Heart rate",
            Field::MaxDepth => "Max depth so far",
            Field::MeanDepth => "Mean depth so far",
            Field::Rate => "Ascent rate",
            Field::Deco => "NDL / deco",
            Field::Gas => "Gas",
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Field::Time => "time",
            Field::Depth => "depth",
            Field::Temp => "temp",
            Field::Pressure => "pressure",
            Field::Hr => "hr",
            Field::MaxDepth => "maxdepth",
            Field::MeanDepth => "meandepth",
            Field::Rate => "rate",
            Field::Deco => "deco",
            Field::Gas => "gas",
        }
    }
}

/// Raw numeric measurement of `sample` for `field`, or `None` if that
/// sample doesn't have it (or for a field that has no per-sample number). Shared by `value_for_field` and the interpolated lookup in
/// `overlay.rs`, so both paths read the same underlying number.
pub fn field_raw_value(sample: &DiveSample, field: Field) -> Option<f64> {
    match field {
        Field::Time | Field::MaxDepth | Field::MeanDepth | Field::Rate | Field::Deco | Field::Gas => None,
        Field::Depth => sample.depth_m,
        Field::Temp => sample.temp_c,
        Field::Pressure => sample.pressure_bar,
        Field::Hr => sample.heart_rate,
    }
}

/// Formats an already-resolved numeric `value` for `field` display. Split
/// out from `value_for_field` so an interpolated (not-directly-logged)
/// value can be formatted identically to a carried-forward one.
pub fn format_field_value(field: Field, value: f64, units: UnitSystem) -> Option<String> {
    match field {
        Field::Time | Field::Deco | Field::Gas => None,
        Field::MaxDepth => {
            let (depth, unit) = units.depth(value);
            Some(format!("Max: {depth} {unit}"))
        }
        Field::MeanDepth => {
            let (depth, unit) = units.depth(value);
            Some(format!("Mean: {depth} {unit}"))
        }
        Field::Rate => Some(units.rate(value)),
        Field::Depth => {
            let (depth, unit) = units.depth(value);
            Some(format!("Depth: {depth} {unit}"))
        }
        Field::Temp => Some(format!("Temp: {}", units.temperature(value))),
        Field::Pressure => Some(format!("Pressure: {}", units.pressure(value))),
        Field::Hr => Some(format!("HR: {:.0} bpm", value)),
    }
}

/// Formats a single field's value for display. Returns `None` when the
/// sample lacks that measurement, or for a field that isn't a single
/// sample's (`build_overlay_lines` makes those).
pub fn value_for_field(sample: &DiveSample, field: Field, units: UnitSystem) -> Option<String> {
    match field {
        Field::Deco => sample.deco.map(|deco| deco.describe(units)),
        Field::Gas => sample.gas.map(Gas::describe),
        _ => field_raw_value(sample, field).and_then(|v| format_field_value(field, v, units)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_field_has_a_name_that_is_listed() {
        let mut names = FIELDS.map(|field| field.as_str());
        for field in FIELDS {
            assert_eq!(Field::parse(field.as_str()), Some(field));
        }
        names.sort();
        assert_eq!(names, ALLOWED_FIELD_NAMES);
    }

    #[test]
    fn gases_and_stops_read_like_on_a_dive_computer() {
        let gas = |oxygen, helium| Gas::from_fractions(oxygen, helium).map(Gas::describe);
        assert_eq!(gas(0.209, 0.0).unwrap(), "Gas: Air");
        assert_eq!(gas(0.32, 0.0).unwrap(), "Gas: Nitrox 32");
        assert_eq!(gas(0.18, 0.45).unwrap(), "Gas: Trimix 18/45");
        assert_eq!(gas(1.0, 0.0).unwrap(), "Gas: Oxygen");
        assert_eq!(gas(32.0, 0.0), None);
        let deco = |deco: Deco| deco.describe(UnitSystem::Metric);
        assert_eq!(deco(Deco::NoStop { sec: 2759.0 }), "NDL: 45 min");
        let stop = |sec| Deco::Stop { depth_m: 6.0, sec };
        assert_eq!(deco(stop(Some(121.0))), "Deco: 6 m, 3 min");
        assert_eq!(stop(None).describe(UnitSystem::Imperial), "Deco: 20 ft");
    }
}
