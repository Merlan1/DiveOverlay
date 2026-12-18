use std::collections::HashMap;
use std::fs;
use std::path::Path;

use chrono::NaiveDateTime;

use crate::error::CoreError;
use crate::import::load_dives;
use crate::model::{Deco, DiveSample, Field, ALLOWED_FIELD_NAMES};
use crate::units::{fahrenheit_to_celsius, feet_to_meters, psi_to_bar, UnitSystem};

const COLUMN_MAP_KEYS: [&str; 9] = [
    "time", "depth", "temp", "pressure", "hr", "ndl", "date", "clock", "units",
];

pub(crate) fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

/// The delimiter used most in the header row, not counting quoted text.
/// German spreadsheets write `;`, since `,` is their decimal separator.
fn detect_delimiter(bytes: &[u8]) -> u8 {
    let mut counts = [(b',', 0), (b';', 0), (b'\t', 0)];
    let mut quoted = false;
    for &byte in bytes.trim_ascii_start() {
        match byte {
            b'"' => quoted = !quoted,
            b'\n' | b'\r' if !quoted => break,
            _ if !quoted => counts
                .iter_mut()
                .filter(|(delimiter, _)| *delimiter == byte)
                .for_each(|(_, n)| *n += 1),
            _ => {}
        }
    }
    let mut best = counts[0];
    for candidate in counts {
        if candidate.1 > best.1 {
            best = candidate;
        }
    }
    best.0
}

/// The one way to open a dive log, so every reader agrees on its format.
fn csv_reader(bytes: &[u8]) -> csv::Reader<&[u8]> {
    let bytes = strip_bom(bytes);
    csv::ReaderBuilder::new()
        .flexible(true)
        .delimiter(detect_delimiter(bytes))
        .from_reader(bytes)
}

fn normalize_header(h: &str) -> String {
    h.trim().trim_matches('"').to_string()
}

pub fn parse_duration_to_seconds(value: &str) -> Result<f64, CoreError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(CoreError::InvalidDuration("Empty time value".to_string()));
    }

    // Rust's f64 parser accepts "nan"/"inf"; neither is a usable duration
    // (and NaN would break sorting of the sample list), so reject them here.
    let finite = |v: f64| if v.is_finite() { Some(v) } else { None };

    if !value.contains(':') {
        return value
            .parse::<f64>()
            .ok()
            .and_then(finite)
            .ok_or_else(|| CoreError::InvalidDuration(value.to_string()));
    }

    let parts: Vec<&str> = value.split(':').collect();
    let err = || CoreError::InvalidDuration(format!("Unknown time format: {value}"));
    match parts.len() {
        2 => {
            let minutes: i64 = parts[0].parse().map_err(|_| err())?;
            let seconds: f64 = parts[1].parse().ok().and_then(finite).ok_or_else(err)?;
            Ok(minutes as f64 * 60.0 + seconds)
        }
        3 => {
            let hours: i64 = parts[0].parse().map_err(|_| err())?;
            let minutes: i64 = parts[1].parse().map_err(|_| err())?;
            let seconds: f64 = parts[2].parse().ok().and_then(finite).ok_or_else(err)?;
            Ok(hours as f64 * 3600.0 + minutes as f64 * 60.0 + seconds)
        }
        _ => Err(err()),
    }
}

/// Formats to whole seconds (`mm:ss` / `hh:mm:ss`), rounding -- what the
/// overlay's "Dive time" line shows.
pub fn format_duration(seconds: f64) -> String {
    let total = seconds.round().max(0.0) as i64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let sec = total % 60;
    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{sec:02}")
    } else {
        format!("{minutes:02}:{sec:02}")
    }
}

/// Like `format_duration` but keeps fractional seconds (to the millisecond,
/// trailing zeros trimmed, e.g. `00:10.5`), so a value round-trips through
/// `parse_duration_to_seconds` without being rounded to a whole second.
/// Used where the string is *stored* (the GUI's per-clip CSV sync field)
/// rather than displayed.
pub fn format_duration_precise(seconds: f64) -> String {
    let millis_total = (seconds.max(0.0) * 1000.0).round() as i64;
    let millis = millis_total % 1000;
    if millis == 0 {
        return format_duration((millis_total / 1000) as f64);
    }
    let total = millis_total / 1000;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let sec = total % 60;
    let frac = format!("{millis:03}");
    let frac = frac.trim_end_matches('0');
    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{sec:02}.{frac}")
    } else {
        format!("{minutes:02}:{sec:02}.{frac}")
    }
}

/// `format_duration_precise` with a leading `-` for negative values, which
/// `format_duration_precise` itself clamps away.
///
/// Used to report where auto-sync placed a clip: a clip recorded before the
/// diver descended has a negative dive start, and reporting it as `00:00`
/// would hide exactly the case the accompanying warning is about.
pub fn format_signed_duration_precise(seconds: f64) -> String {
    let sign = if seconds < 0.0 { "-" } else { "" };
    format!("{sign}{}", format_duration_precise(seconds.abs()))
}

pub fn parse_optional_float(value: Option<&str>) -> Option<f64> {
    let text = value?.trim().trim_matches('"');
    if text.is_empty() {
        return None;
    }
    text.replace(',', ".").parse::<f64>().ok()
}

/// Two-phase column resolution, ported verbatim from the original's
/// `find_column`: an exact-match pass over `candidates` in order first,
/// then a substring pass iterating headers x candidates. Both phases and
/// their iteration order are load-bearing for ambiguous-header resolution.
pub fn find_column_index(headers: &[String], candidates: &[&str]) -> Option<usize> {
    let normalized: Vec<String> = headers.iter().map(|h| h.to_lowercase().trim().to_string()).collect();

    for candidate in candidates {
        if let Some(idx) = normalized.iter().position(|key| key == candidate) {
            return Some(idx);
        }
    }

    for (idx, key) in normalized.iter().enumerate() {
        for candidate in candidates {
            if key.contains(candidate) {
                return Some(idx);
            }
        }
    }

    None
}

pub fn read_csv_headers(csv_path: &Path) -> Result<Vec<String>, CoreError> {
    let bytes = fs::read(csv_path)?;
    let mut reader = csv_reader(&bytes);
    let headers = reader.headers()?.iter().map(normalize_header).collect::<Vec<_>>();
    if headers.is_empty() {
        return Err(CoreError::NoHeader);
    }
    Ok(headers)
}

/// `find_column_index` with one header index masked out, so a column already
/// claimed for another purpose can't be matched again by the substring pass.
fn find_column_index_excluding(headers: &[String], candidates: &[&str], exclude: Option<usize>) -> Option<usize> {
    match exclude {
        None => find_column_index(headers, candidates),
        Some(skip) => {
            let masked: Vec<String> = headers
                .iter()
                .enumerate()
                .map(|(i, h)| if i == skip { String::new() } else { h.clone() })
                .collect();
            find_column_index(&masked, candidates)
        }
    }
}

const NDL_HEADERS: [&str; 5] = ["ndl", "sample ndl", "no deco", "no deco time", "no decompression limit"];

/// A no-stop time: `mm:ss`, or a plain number of minutes.
fn parse_ndl(text: &str) -> Option<Deco> {
    let sec = if text.contains(':') {
        parse_duration_to_seconds(text.trim().trim_matches('"')).ok()?
    } else {
        parse_optional_float(Some(text))? * 60.0
    };
    (sec >= 0.0).then_some(Deco::NoStop { sec })
}

const ELAPSED_TIME_CANDIDATES: [&str; 3] = ["sample time (min)", "sample time", "time"];

/// Resolves the CSV's date and wall-clock time columns (for auto-sync),
/// honoring `date=`/`clock=` overrides from `--column-map` first. Without
/// an override, the wall-clock heuristic deliberately skips whichever
/// column holds the *elapsed* dive time: with no exact `time` header, the
/// substring pass would otherwise happily pick `sample time (min)` as the
/// clock column and every datetime parse would fail.
pub fn read_csv_datetime_columns(
    csv_path: &Path,
    column_map: &HashMap<String, String>,
) -> Result<(Option<String>, Option<String>), CoreError> {
    let headers = read_csv_headers(csv_path)?;
    let (date_idx, clock_idx) = datetime_column_indices(&headers, column_map)?;
    Ok((
        date_idx.map(|i| headers[i].clone()),
        clock_idx.map(|i| headers[i].clone()),
    ))
}

fn datetime_column_indices(
    headers: &[String],
    column_map: &HashMap<String, String>,
) -> Result<(Option<usize>, Option<usize>), CoreError> {
    let elapsed_idx =
        resolve_from_map(column_map, headers, "time")?.or_else(|| find_column_index(headers, &ELAPSED_TIME_CANDIDATES));
    let date_idx = resolve_from_map(column_map, headers, "date")?
        .or_else(|| find_column_index(headers, &["date", "datum", "sample date"]));
    let clock_idx = resolve_from_map(column_map, headers, "clock")?
        .or_else(|| find_column_index_excluding(headers, &["time", "zeit", "clock time", "clock"], elapsed_idx));
    Ok((date_idx, clock_idx))
}

/// A dive's wall-clock start from its date and time cells, or `None` if they
/// are empty or in an unknown format. Meant for telling several dives apart,
/// so not knowing is fine and never an error.
pub(crate) fn parse_start((date, clock): &(String, String)) -> Option<NaiveDateTime> {
    let text = format!("{date} {clock}");
    [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%d.%m.%Y %H:%M:%S",
        "%d.%m.%Y %H:%M",
    ]
    .iter()
    .find_map(|format| NaiveDateTime::parse_from_str(&text, format).ok())
}

/// Reads the first data row's values for the given column names (by
/// normalized header match), used by auto-sync to read the CSV's initial
/// date/clock values without loading the full sample set.
pub fn read_first_row_columns(csv_path: &Path, columns: &[&str]) -> Result<Option<Vec<String>>, CoreError> {
    let bytes = fs::read(csv_path)?;
    let mut reader = csv_reader(&bytes);
    let headers = reader.headers()?.iter().map(normalize_header).collect::<Vec<_>>();
    if headers.is_empty() {
        return Err(CoreError::NoHeader);
    }

    let indices: Vec<Option<usize>> = columns
        .iter()
        .map(|col| {
            let col_lower = col.to_lowercase();
            headers.iter().position(|h| h.to_lowercase() == col_lower)
        })
        .collect();

    let Some(record) = reader.records().next() else {
        return Ok(None);
    };
    let record = record?;

    let values = indices
        .into_iter()
        .map(|idx| {
            idx.and_then(|i| record.get(i))
                .unwrap_or("")
                .trim()
                .trim_matches('"')
                .to_string()
        })
        .collect();
    Ok(Some(values))
}

pub fn parse_fields(value: &str) -> Result<Vec<Field>, CoreError> {
    let raw_fields: Vec<String> = value
        .split(',')
        .map(|v| v.trim().to_lowercase())
        .filter(|v| !v.is_empty())
        .collect();
    if raw_fields.is_empty() {
        return Err(CoreError::InvalidFields("--fields must not be empty".to_string()));
    }

    let mut fields = Vec::new();
    let mut unknown = Vec::new();
    for raw in &raw_fields {
        match Field::parse(raw) {
            Some(field) => fields.push(field),
            None => unknown.push(raw.clone()),
        }
    }

    if !unknown.is_empty() {
        return Err(CoreError::InvalidFields(format!(
            "Unknown fields in --fields: {}. Allowed: {}",
            unknown.join(", "),
            ALLOWED_FIELD_NAMES.join(", ")
        )));
    }

    Ok(fields)
}

pub fn parse_column_map(value: &str) -> Result<HashMap<String, String>, CoreError> {
    let mut mapping = HashMap::new();
    let value = value.trim();
    if value.is_empty() {
        return Ok(mapping);
    }

    for part in value.split(',').map(|p| p.trim()).filter(|p| !p.is_empty()) {
        let Some((key, col)) = part.split_once('=') else {
            return Err(CoreError::InvalidColumnMap(
                "--column-map format: key=ColumnName, e.g. time=TIME,depth=Depth".to_string(),
            ));
        };
        let key = key.trim();
        let col = col.trim();
        if !COLUMN_MAP_KEYS.contains(&key) {
            return Err(CoreError::InvalidColumnMap(format!("Unknown column-map key: {key}")));
        }
        if col.is_empty() {
            return Err(CoreError::InvalidColumnMap(
                "Column name in --column-map must not be empty".to_string(),
            ));
        }
        if key == "units" && UnitSystem::parse(col).is_none() {
            return Err(CoreError::InvalidColumnMap(format!(
                "Unknown units in --column-map: {col} (expected: metric or imperial)"
            )));
        }
        mapping.insert(key.to_string(), col.to_string());
    }

    Ok(mapping)
}

fn resolve_from_map(
    column_map: &HashMap<String, String>,
    headers: &[String],
    key: &str,
) -> Result<Option<usize>, CoreError> {
    let Some(mapped) = column_map.get(key).map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let mapped_lower = mapped.to_lowercase();
    match headers.iter().position(|h| h.to_lowercase() == mapped_lower) {
        Some(idx) => Ok(Some(idx)),
        None => Err(CoreError::ColumnNotFound(mapped.to_string())),
    }
}

/// Reads a cell of the elapsed-time column. A plain number is in the unit the
/// header names, so `0.5` under `sample time (min)` is 30 s. `mm:ss` means the
/// same under any header, and dive computers do write it under `(min)`.
fn parse_elapsed_sec(value: &str, header: &str) -> Result<f64, CoreError> {
    let header = header.to_lowercase();
    let in_minutes = header.contains("(min)") || header.contains("[min]");
    let seconds = parse_duration_to_seconds(&value.replace(',', "."))?;
    Ok(if in_minutes && !value.contains(':') {
        seconds * 60.0
    } else {
        seconds
    })
}

/// How to turn a column's numbers into the metric ones a `DiveSample` holds.
/// A unit in the header counts, then the `units` of the column map.
fn to_metric(header: &str, imperial_units: &[&str], imperial: bool, convert: fn(f64) -> f64) -> fn(f64) -> f64 {
    let header = header.to_lowercase();
    let unit = header
        .rsplit_once(['(', '['])
        .map(|(_, unit)| unit.trim_matches([')', ']', ' ', '°']));
    let is_imperial = match unit {
        Some(unit) if imperial_units.contains(&unit) => true,
        Some("m" | "meter" | "meters" | "c" | "celsius" | "bar") => false,
        _ => imperial,
    };
    if is_imperial {
        convert
    } else {
        |value| value
    }
}

/// One dive of a log file, which may hold several.
#[derive(Debug, Clone)]
pub struct LoggedDive {
    /// The diver's number for it, if the file says.
    pub number: Option<String>,
    /// By the dive computer's clock, so local time.
    pub start: Option<NaiveDateTime>,
    pub samples: Vec<DiveSample>,
}

/// Loads a log of any format that holds a single dive.
pub fn load_samples(csv_path: &Path, column_map: &HashMap<String, String>) -> Result<Vec<DiveSample>, CoreError> {
    load_samples_from_bytes(&fs::read(csv_path)?, column_map)
}

/// `load_samples` for a log that is already in memory: a browser hands over
/// a picked file's contents, never a path.
pub fn load_samples_from_bytes(
    bytes: &[u8],
    column_map: &HashMap<String, String>,
) -> Result<Vec<DiveSample>, CoreError> {
    let mut dives = load_dives(bytes, column_map)?;
    // Mixing them would put one dive's readings on another's video.
    if dives.len() > 1 {
        return Err(CoreError::SeveralDives(dives.len()));
    }
    Ok(dives.remove(0).samples)
}

/// A dive while its rows are being collected.
struct DiveRows {
    number: String,
    start: (String, String),
    samples: Vec<DiveSample>,
}

impl DiveRows {
    /// Whether a row belongs to this dive. Empty cells match anything, since
    /// some exports fill in the dive's details on its first row only.
    fn takes(&self, number: &str, start: &(String, String), elapsed_sec: f64, is_latest: bool) -> bool {
        let same_number = number.is_empty() || number == self.number;
        let same_start = (start.0.is_empty() && start.1.is_empty()) || *start == self.start;
        // Some computers log the time of day per sample. That's still the
        // same dive as long as the dive time doesn't start over.
        let carries_on = is_latest && self.samples.last().is_some_and(|last| elapsed_sec >= last.elapsed_sec);
        same_number && (same_start || carries_on)
    }
}

/// Loads every dive in a CSV, in the order they appear, telling them apart by
/// dive number and start time.
pub fn load_dives_from_bytes(bytes: &[u8], column_map: &HashMap<String, String>) -> Result<Vec<LoggedDive>, CoreError> {
    let mut reader = csv_reader(bytes);
    let headers = reader.headers()?.iter().map(normalize_header).collect::<Vec<_>>();
    if headers.is_empty() {
        return Err(CoreError::NoHeader);
    }

    let number_idx = headers.iter().position(|h| {
        let header = h.to_lowercase();
        ["dive number", "dive no", "dive no.", "dive #"].contains(&header.as_str())
    });
    let (date_idx, clock_idx) = datetime_column_indices(&headers, column_map).unwrap_or_default();
    let time_idx = resolve_from_map(column_map, &headers, "time")?
        .or_else(|| find_column_index(&headers, &ELAPSED_TIME_CANDIDATES));
    let depth_idx = resolve_from_map(column_map, &headers, "depth")?
        .or_else(|| find_column_index(&headers, &["sample depth (m)", "sample depth", "depth"]));
    let temp_idx = resolve_from_map(column_map, &headers, "temp")?.or_else(|| {
        find_column_index(
            &headers,
            &["sample temperature (c)", "sample temperature", "temperature"],
        )
    });
    let pressure_idx = resolve_from_map(column_map, &headers, "pressure")?
        .or_else(|| find_column_index(&headers, &["sample pressure (bar)", "sample pressure", "pressure"]));
    let hr_idx = resolve_from_map(column_map, &headers, "hr")?.or_else(|| {
        find_column_index(
            &headers,
            &["sample heartrate", "sample heart rate", "heartrate", "heart rate"],
        )
    });

    // Only by its full name: three letters turn up inside other words.
    let ndl_idx = resolve_from_map(column_map, &headers, "ndl")?.or_else(|| {
        headers.iter().position(|header| {
            let header = header.to_lowercase();
            NDL_HEADERS.contains(&header.trim_end_matches("(min)").trim())
        })
    });

    let time_idx = time_idx.ok_or(CoreError::MissingTimeColumn)?;
    let depth_idx = depth_idx.ok_or(CoreError::MissingDepthColumn)?;

    let imperial = column_map.get("units").and_then(|units| UnitSystem::parse(units)) == Some(UnitSystem::Imperial);
    let header = |idx: Option<usize>| idx.map_or("", |i| headers[i].as_str());
    let depth_to_m = to_metric(header(Some(depth_idx)), &["ft", "feet"], imperial, feet_to_meters);
    let temp_to_c = to_metric(header(temp_idx), &["f", "fahrenheit"], imperial, fahrenheit_to_celsius);
    let pressure_to_bar = to_metric(header(pressure_idx), &["psi"], imperial, psi_to_bar);

    let mut dives: Vec<DiveRows> = Vec::new();
    for result in reader.records() {
        let record = result?;
        let time_raw = record.get(time_idx).unwrap_or("").trim().trim_matches('"');
        if time_raw.is_empty() {
            continue;
        }

        let elapsed_sec = parse_elapsed_sec(time_raw, &headers[time_idx])?;
        let sample = DiveSample {
            elapsed_sec,
            depth_m: parse_optional_float(record.get(depth_idx)).map(depth_to_m),
            temp_c: temp_idx
                .and_then(|i| parse_optional_float(record.get(i)))
                .map(temp_to_c),
            pressure_bar: pressure_idx
                .and_then(|i| parse_optional_float(record.get(i)))
                .map(pressure_to_bar),
            heart_rate: hr_idx.and_then(|i| parse_optional_float(record.get(i))),
            deco: ndl_idx.and_then(|i| parse_ndl(record.get(i)?)),
            gas: None,
        };

        let cell = |idx: Option<usize>| {
            let text = idx.and_then(|i| record.get(i)).unwrap_or("");
            text.trim().trim_matches('"').to_string()
        };
        let number = cell(number_idx);
        let start = (cell(date_idx), cell(clock_idx));
        let latest = dives.len().wrapping_sub(1);
        // From the back, as rows nearly always continue the latest dive.
        let home = dives
            .iter()
            .enumerate()
            .rposition(|(i, dive)| dive.takes(&number, &start, elapsed_sec, i == latest));
        match home {
            Some(i) => dives[i].samples.push(sample),
            None => dives.push(DiveRows {
                number,
                start,
                samples: vec![sample],
            }),
        }
    }

    if dives.is_empty() {
        return Err(CoreError::NoSamples);
    }
    Ok(dives
        .into_iter()
        .map(|mut dive| {
            dive.samples.sort_by(|a, b| a.elapsed_sec.total_cmp(&b.elapsed_sec));
            LoggedDive {
                start: parse_start(&dive.start),
                number: Some(dive.number).filter(|number| !number.is_empty()),
                samples: dive.samples,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dive_start_is_read_from_the_clock_columns_not_the_elapsed_one() {
        let start = |csv: &str| {
            let dives = load_dives_from_bytes(csv.as_bytes(), &HashMap::new()).unwrap();
            dives[0].start.map(|t| t.to_string())
        };
        assert_eq!(
            start("date,time,sample time (min),depth\n2026-09-06,12:37:01,0:02,1.6\n").as_deref(),
            Some("2026-09-06 12:37:01")
        );
        assert_eq!(start("sample time (min),depth\n0:02,1.6\n"), None);
        assert_eq!(start("date,time,sample time,depth\nyesterday,noon,0:02,1\n"), None);
    }

    #[test]
    fn every_reader_detects_the_delimiter() {
        let dir = std::env::temp_dir().join("dive_overlay_csv_test");
        std::fs::create_dir_all(&dir).unwrap();
        let rows = [
            ["date", "time", "\"sample time (min)\"", "\"depth, (m)\"", "temperature"],
            ["06.09.2026", "12:37:01", "0:10", "\"1,5\"", "\"21,0\""],
            ["06.09.2026", "12:37:01", "0:20", "\"2,5\"", ""],
        ];
        for (name, delimiter) in [("comma", ","), ("semicolon", ";"), ("tab", "\t")] {
            let csv = format!("\u{feff}{}\r\n", rows.map(|row| row.join(delimiter)).join("\r\n"));
            let path = dir.join(format!("{name}.csv"));
            std::fs::write(&path, &csv).unwrap();

            let samples = load_samples(&path, &HashMap::new()).unwrap();
            let read: Vec<_> = samples.iter().map(|s| (s.elapsed_sec, s.depth_m, s.temp_c)).collect();
            assert_eq!(read, [(10.0, Some(1.5), Some(21.0)), (20.0, Some(2.5), None)], "{name}");
            assert_eq!(read_csv_headers(&path).unwrap().len(), 5, "{name}");
            let first = read_first_row_columns(&path, &["time"]).unwrap().unwrap();
            assert_eq!(first, ["12:37:01"], "{name}");
            let dives = load_dives_from_bytes(csv.as_bytes(), &HashMap::new()).unwrap();
            assert_eq!(dives[0].start.unwrap().to_string(), "2026-09-06 12:37:01", "{name}");
        }
    }

    #[test]
    fn unquoted_decimal_commas_work_with_semicolons() {
        let csv = "sample time (min);depth\n0,5;1,5\n1,0;2,5\n";
        let samples = load_samples_from_bytes(csv.as_bytes(), &HashMap::new()).unwrap();
        let read: Vec<_> = samples.iter().map(|s| (s.elapsed_sec, s.depth_m)).collect();
        assert_eq!(read, [(30.0, Some(1.5)), (60.0, Some(2.5))]);
    }

    /// Each dive's number and elapsed seconds.
    fn split(csv: &str) -> Vec<(Option<String>, Vec<f64>)> {
        let dives = load_dives_from_bytes(csv.as_bytes(), &HashMap::new()).unwrap();
        dives
            .into_iter()
            .map(|d| (d.number, d.samples.iter().map(|s| s.elapsed_sec).collect()))
            .collect()
    }

    #[test]
    fn several_dives_are_split_by_number_or_start() {
        let by_number = "dive number,sample time,depth\n7,0:02,1\n7,0:04,2\n8,0:02,3\n8,0:04,4\n";
        let both = vec![2.0, 4.0];
        assert_eq!(
            split(by_number),
            [
                (Some("7".to_string()), both.clone()),
                (Some("8".to_string()), both.clone())
            ]
        );

        let by_start = "date,time,sample time,depth\n2026-09-06,12:00,0:02,1\n2026-09-06,12:00,0:04,2\n\
                        2026-09-06,15:00,0:02,3\n2026-09-06,15:00,0:04,4\n";
        assert_eq!(split(by_start), [(None, both.clone()), (None, both.clone())]);

        // Sorted by dive time instead of by dive.
        let mixed = "dive number,sample time,depth\n7,0:02,1\n8,0:02,3\n7,0:04,2\n8,0:04,4\n";
        assert_eq!(split(mixed), split(by_number));
        // Details on the first row only.
        let sparse = "dive number,sample time,depth\n7,0:02,1\n,0:04,2\n8,0:02,3\n,0:04,4\n";
        assert_eq!(split(sparse), split(by_number));

        let err = load_samples_from_bytes(by_number.as_bytes(), &HashMap::new()).unwrap_err();
        assert!(err.to_string().contains("2 dives"), "{err}");
    }

    #[test]
    fn a_time_of_day_per_sample_is_still_one_dive() {
        let csv = "date,time,sample time,depth\n2026-09-06,12:00:02,0:02,1\n2026-09-06,12:00:04,0:04,2\n";
        assert_eq!(split(csv), [(None, vec![2.0, 4.0])]);
    }

    fn dive_csv_path() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("dive.csv")
    }

    #[test]
    fn parses_mmss_and_hhmmss() {
        assert_eq!(parse_duration_to_seconds("0:10").unwrap(), 10.0);
        assert_eq!(parse_duration_to_seconds("1:30").unwrap(), 90.0);
        assert_eq!(parse_duration_to_seconds("1:00:00").unwrap(), 3600.0);
        assert_eq!(parse_duration_to_seconds("5.5").unwrap(), 5.5);
    }

    fn elapsed(csv: &str) -> Vec<f64> {
        let samples = load_samples_from_bytes(csv.as_bytes(), &HashMap::new()).unwrap();
        samples.iter().map(|s| s.elapsed_sec).collect()
    }

    #[test]
    fn plain_numbers_are_minutes_if_the_header_says_so() {
        for header in ["sample time (min)", "Time [MIN]"] {
            let csv = format!("{header},depth\n0.5,1\n\"1,5\",2\n2,3\n");
            assert_eq!(elapsed(&csv), [30.0, 90.0, 120.0], "{header}");
        }
        assert_eq!(elapsed("sample time (min),depth\n0:10,1\n1:30,2\n"), [10.0, 90.0]);
        assert_eq!(elapsed("sample time,depth\n0.5,1\n90,2\n"), [0.5, 90.0]);
        assert_eq!(elapsed("sample time (s),depth\n10,1\n90,2\n"), [10.0, 90.0]);
    }

    #[test]
    fn rejects_empty_duration() {
        assert!(parse_duration_to_seconds("").is_err());
        assert!(parse_duration_to_seconds("   ").is_err());
    }

    #[test]
    fn rejects_non_finite_durations() {
        assert!(parse_duration_to_seconds("nan").is_err());
        assert!(parse_duration_to_seconds("inf").is_err());
        assert!(parse_duration_to_seconds("1:NaN").is_err());
    }

    #[test]
    fn load_samples_does_not_panic_on_nan_time_value() {
        let dir = std::env::temp_dir().join("dive_overlay_csv_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nan.csv");
        std::fs::write(&path, "sample time (min),sample depth (m)\n0:10,1.0\nnan,2.0\n").unwrap();
        assert!(load_samples(&path, &HashMap::new()).is_err());
    }

    #[test]
    fn format_duration_round_trip() {
        assert_eq!(format_duration(10.0), "00:10");
        assert_eq!(format_duration(90.0), "01:30");
        assert_eq!(format_duration(3600.0), "01:00:00");
        assert_eq!(format_duration(-5.0), "00:00");
    }

    #[test]
    fn format_duration_precise_keeps_fractional_seconds_and_round_trips() {
        assert_eq!(format_duration_precise(10.0), "00:10");
        assert_eq!(format_duration_precise(10.5), "00:10.5");
        assert_eq!(format_duration_precise(9.5), "00:09.5");
        assert_eq!(format_duration_precise(3661.25), "01:01:01.25");
        assert_eq!(format_duration_precise(9.9999), "00:10");
        for v in [0.0, 0.5, 9.5, 10.5, 59.5, 61.25, 3600.75] {
            let s = format_duration_precise(v);
            assert!((parse_duration_to_seconds(&s).unwrap() - v).abs() < 1e-9, "{v} -> {s}");
        }
    }

    #[test]
    fn datetime_columns_skip_elapsed_time_column_and_honor_column_map() {
        let dir = std::env::temp_dir().join("dive_overlay_csv_test");
        std::fs::create_dir_all(&dir).unwrap();

        // No exact "time" header: the clock heuristic must not grab the
        // elapsed "sample time (min)" column.
        let path = dir.join("no_clock.csv");
        std::fs::write(&path, "date,sample time (min),sample depth (m)\n2025-07-05,0:10,1.0\n").unwrap();
        let (date, clock) = read_csv_datetime_columns(&path, &HashMap::new()).unwrap();
        assert_eq!(date.as_deref(), Some("date"));
        assert_eq!(clock, None);

        // ...but a clock column with an unusual name still matches by substring.
        let path = dir.join("time_of_day.csv");
        std::fs::write(
            &path,
            "date,sample time (min),Time of day,sample depth (m)\n2025-07-05,0:10,15:32:55,1.0\n",
        )
        .unwrap();
        let (_, clock) = read_csv_datetime_columns(&path, &HashMap::new()).unwrap();
        assert_eq!(clock.as_deref(), Some("Time of day"));

        // Explicit overrides win over every heuristic.
        let path = dir.join("mapped.csv");
        std::fs::write(
            &path,
            "D,C,sample time (min),sample depth (m)\n2025-07-05,15:32:55,0:10,1.0\n",
        )
        .unwrap();
        let mut map = HashMap::new();
        map.insert("date".to_string(), "D".to_string());
        map.insert("clock".to_string(), "c".to_string());
        let (date, clock) = read_csv_datetime_columns(&path, &map).unwrap();
        assert_eq!(date.as_deref(), Some("D"));
        assert_eq!(clock.as_deref(), Some("C"));

        map.insert("clock".to_string(), "missing".to_string());
        assert!(read_csv_datetime_columns(&path, &map).is_err());
    }

    #[test]
    fn optional_float_handles_comma_decimals_and_blanks() {
        assert_eq!(parse_optional_float(Some("24,0")), Some(24.0));
        assert_eq!(parse_optional_float(Some("")), None);
        assert_eq!(parse_optional_float(Some("  ")), None);
        assert_eq!(parse_optional_float(None), None);
        assert_eq!(parse_optional_float(Some("\"1.1\"")), Some(1.1));
    }

    #[test]
    fn find_column_index_exact_then_substring() {
        let headers = vec!["Sample Depth (m)".to_string(), "sample time (min)".to_string()];
        assert_eq!(find_column_index(&headers, &["sample depth (m)", "depth"]), Some(0));
        assert_eq!(find_column_index(&headers, &["depth"]), Some(0));
        assert_eq!(find_column_index(&headers, &["nonexistent"]), None);
    }

    #[test]
    fn parse_fields_rejects_unknown() {
        assert!(parse_fields("time,depth").is_ok());
        assert!(parse_fields("").is_err());
        assert!(parse_fields("time,bogus").is_err());
    }

    #[test]
    fn parse_column_map_rejects_unknown_key() {
        let map = parse_column_map("time=TIME,depth=Depth").unwrap();
        assert_eq!(map.get("time").unwrap(), "TIME");
        assert!(parse_column_map("bogus=Foo").is_err());
        assert!(parse_column_map("time=").is_err());
    }

    #[test]
    fn loads_real_dive_csv_fixture() {
        let samples = load_samples(&dive_csv_path(), &HashMap::new()).unwrap();
        assert!(!samples.is_empty());
        // sorted ascending by elapsed_sec
        for pair in samples.windows(2) {
            assert!(pair[0].elapsed_sec <= pair[1].elapsed_sec);
        }
        // first sample per dive.csv: 0:10 -> 10s, depth 1.1m, no temp/pressure
        assert_eq!(samples[0].elapsed_sec, 10.0);
        assert_eq!(samples[0].depth_m, Some(1.1));
    }

    #[test]
    fn column_map_override_takes_precedence() {
        let mut map = HashMap::new();
        map.insert("depth".to_string(), "sample depth (m)".to_string());
        let samples = load_samples(&dive_csv_path(), &map).unwrap();
        assert!(!samples.is_empty());
    }

    #[test]
    fn reads_the_no_stop_time() {
        let ndl = |csv: &str| load_samples_from_bytes(csv.as_bytes(), &HashMap::new()).unwrap()[0].deco;
        assert_eq!(
            ndl("time,depth,NDL (min)\n1,2,45\n"),
            Some(Deco::NoStop { sec: 2700.0 })
        );
        assert_eq!(ndl("time,depth,ndl\n1,2,45:30\n"), Some(Deco::NoStop { sec: 2730.0 }));
        assert_eq!(ndl("time,depth,ndl\n1,2,\n"), None);
        assert_eq!(ndl("time,depth,handling\n1,2,45\n"), None);
    }

    #[test]
    fn imperial_columns_are_converted() {
        let first = |csv: &str, map: &str| {
            let map = parse_column_map(map).unwrap();
            let sample = load_samples_from_bytes(csv.as_bytes(), &map).unwrap().remove(0);
            let tenth = |value: Option<f64>| (value.unwrap() * 10.0).round() / 10.0;
            (tenth(sample.depth_m), tenth(sample.temp_c), tenth(sample.pressure_bar))
        };
        let values = "0:02,100,68,2900.8";
        let with_units =
            format!("sample time,sample depth (ft),sample temperature (°F),sample pressure (psi)\n{values}\n");
        let without = format!("sample time,depth,temperature,pressure\n{values}\n");
        let mixed = format!("sample time,depth [m],temperature,pressure (bar)\n{values}\n");
        assert_eq!(first(&with_units, ""), (30.5, 20.0, 200.0));
        assert_eq!(first(&without, "units=imperial"), (30.5, 20.0, 200.0));
        assert_eq!(first(&without, ""), (100.0, 68.0, 2900.8));
        assert_eq!(first(&mixed, "units=imperial"), (100.0, 20.0, 2900.8));
        assert!(parse_column_map("units=nautical").is_err());
    }
}
