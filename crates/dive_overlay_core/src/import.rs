//! Reading dive logs of any supported format: CSV, UDDF and Subsurface's own
//! files. The format is told from the contents, as file names say little
//! (Subsurface saves `.ssrf` and `.xml`).
//!
//! Works on bytes rather than paths, so the browser app can use it too.

use std::collections::HashMap;

use chrono::NaiveDateTime;
use roxmltree::{Document, Node, ParsingOptions};

use crate::csv_data::{
    load_dives_from_bytes, parse_duration_to_seconds, parse_optional_float, parse_start, strip_bom, LoggedDive,
};
use crate::error::CoreError;
use crate::model::DiveSample;

/// File extensions a dive log may have.
pub const LOG_EXTENSIONS: [&str; 4] = ["csv", "uddf", "ssrf", "xml"];

const ZERO_CELSIUS_IN_KELVIN: f64 = 273.15;
const PASCAL_PER_BAR: f64 = 100_000.0;

/// Loads every dive in a log, in the order they appear. `column_map` only
/// applies to CSVs.
pub fn load_dives(bytes: &[u8], column_map: &HashMap<String, String>) -> Result<Vec<LoggedDive>, CoreError> {
    if is_xml(bytes) {
        load_xml(bytes)
    } else {
        load_dives_from_bytes(bytes, column_map)
    }
}

/// Whether an XML file looks like a dive log. Some cameras put an XML file
/// with the recording's details next to every video.
pub fn is_dive_xml(bytes: &[u8]) -> bool {
    let start = &bytes[..bytes.len().min(4096)];
    let start = String::from_utf8_lossy(start).to_lowercase();
    is_xml(bytes) && ["<uddf", "<divelog", "<dives"].iter().any(|root| start.contains(root))
}

fn is_xml(bytes: &[u8]) -> bool {
    strip_bom(bytes).trim_ascii_start().starts_with(b"<")
}

fn load_xml(bytes: &[u8]) -> Result<Vec<LoggedDive>, CoreError> {
    // Everything read from these files is plain ASCII, so a name in another
    // encoding may come out garbled without doing any harm.
    let text = String::from_utf8_lossy(strip_bom(bytes));
    let options = ParsingOptions {
        allow_dtd: true,
        ..ParsingOptions::default()
    };
    let document = Document::parse_with_options(&text, options)
        .map_err(|e| CoreError::Other(format!("This XML file is damaged: {e}")))?;

    let root = document.root_element();
    let read_dive = match root.tag_name().name().to_lowercase().as_str() {
        "uddf" => uddf_dive,
        "divelog" | "dives" => subsurface_dive,
        _ => {
            let name = root.tag_name().name();
            return Err(CoreError::Other(format!(
            "This XML file isn't a supported dive log (it starts with <{name}>). Supported are UDDF and Subsurface."
        )));
        }
    };
    let dives: Vec<LoggedDive> = root
        .descendants()
        .filter(|node| node.has_tag_name_of("dive"))
        .map(read_dive)
        // Dives entered by hand have no profile.
        .filter(|dive| dive.samples.len() >= 2)
        .collect();
    if dives.is_empty() {
        return Err(CoreError::Other(
            "It contains no dives with samples (a depth profile).".to_string(),
        ));
    }
    Ok(dives)
}

trait NodeExt<'a, 'input> {
    /// Compares the name alone: UDDF files come with and without namespace.
    fn has_tag_name_of(&self, name: &str) -> bool;
    fn child_named(&self, name: &str) -> Option<Node<'a, 'input>>;
    fn child_number(&self, name: &str) -> Option<f64>;
}

impl<'a, 'input> NodeExt<'a, 'input> for Node<'a, 'input> {
    fn has_tag_name_of(&self, name: &str) -> bool {
        self.is_element() && self.tag_name().name() == name
    }

    fn child_named(&self, name: &str) -> Option<Node<'a, 'input>> {
        self.children().find(|child| child.has_tag_name_of(name))
    }

    fn child_number(&self, name: &str) -> Option<f64> {
        self.child_named(name).and_then(|child| number(child.text()))
    }
}

fn number(text: Option<&str>) -> Option<f64> {
    parse_optional_float(text).filter(|value| value.is_finite())
}

fn sorted(mut samples: Vec<DiveSample>) -> Vec<DiveSample> {
    samples.sort_by(|a, b| a.elapsed_sec.total_cmp(&b.elapsed_sec));
    samples
}

/// UDDF uses SI units throughout: seconds, metres, kelvin and pascal.
fn uddf_dive(dive: Node) -> LoggedDive {
    let before = dive.child_named("informationbeforedive");
    let detail = |name: &str| before.and_then(|node| node.child_named(name)?.text());

    let waypoints: Vec<Node> = dive
        .children()
        .filter(|child| child.has_tag_name_of("samples"))
        .flat_map(|samples| samples.children())
        .filter(|child| child.has_tag_name_of("waypoint"))
        .collect();
    // A diver with several tanks would see the pressure jump between them.
    let tank = waypoints
        .iter()
        .find_map(|waypoint| waypoint.child_named("tankpressure"))
        .map(|pressure| pressure.attribute("ref"));
    // Programs without a temperature to write put exactly 0 degrees instead.
    let has_temperature = waypoints
        .iter()
        .filter_map(|waypoint| waypoint.child_number("temperature"))
        .any(|kelvin| kelvin != ZERO_CELSIUS_IN_KELVIN);

    let samples = waypoints
        .iter()
        .filter_map(|waypoint| {
            let pressure = waypoint
                .children()
                .filter(|child| child.has_tag_name_of("tankpressure"))
                .find(|pressure| Some(pressure.attribute("ref")) == tank)
                .and_then(|pressure| number(pressure.text()));
            Some(DiveSample {
                elapsed_sec: waypoint.child_number("divetime")?,
                depth_m: waypoint.child_number("depth"),
                // Anything colder isn't in kelvin, and guessing the unit
                // could burn a wrong temperature into the video.
                temp_c: waypoint
                    .child_number("temperature")
                    .filter(|kelvin| has_temperature && *kelvin > 200.0)
                    .map(|kelvin| kelvin - ZERO_CELSIUS_IN_KELVIN),
                pressure_bar: pressure.filter(|pascal| *pascal > 0.0).map(|p| p / PASCAL_PER_BAR),
                heart_rate: waypoint
                    .child_number("heartrate")
                    .filter(|rate| (20.0..=250.0).contains(rate)),
            })
        })
        .collect();

    LoggedDive {
        number: detail("divenumber")
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty()),
        start: detail("datetime").and_then(parse_iso_datetime),
        samples: sorted(samples),
    }
}

/// Dive computers don't know their time zone, so this is local time even if
/// the exporting program appended a `Z`. An offset is dropped for the same
/// reason: the time in front of it is the local one.
fn parse_iso_datetime(text: &str) -> Option<NaiveDateTime> {
    let text = text.trim();
    let to_seconds = text.get(..19).unwrap_or(text);
    ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S"]
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(to_seconds, format).ok())
        .or_else(|| NaiveDateTime::parse_from_str(text.get(..16)?, "%Y-%m-%dT%H:%M").ok())
}

/// Subsurface writes metric values with their unit (`depth='12.3 m'`), and
/// leaves out whatever didn't change since the previous sample.
fn subsurface_dive(dive: Node) -> LoggedDive {
    let samples_of = |parent: Node| -> Vec<DiveSample> {
        let nodes: Vec<Node> = parent
            .children()
            .filter(|child| child.has_tag_name_of("sample"))
            .collect();
        // `pressure` or, per sensor, `pressure0`, `pressure1`... Only the
        // first is used: the readings would jump between the tanks.
        let pressure = nodes
            .iter()
            .flat_map(|node| node.attributes())
            .map(|attribute| attribute.name())
            .find(|name| {
                name.strip_prefix("pressure")
                    .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()))
            });
        let samples = nodes.iter().filter_map(|node| {
            let value = |name: &str| number(node.attribute(name)?.split_whitespace().next());
            Some(DiveSample {
                elapsed_sec: parse_duration_to_seconds(node.attribute("time")?.split_whitespace().next()?).ok()?,
                depth_m: value("depth"),
                temp_c: value("temp"),
                pressure_bar: pressure.and_then(value),
                heart_rate: value("heartbeat"),
            })
        });
        sorted(samples.collect())
    };

    // A dive recorded by several computers has one block for each, the
    // diver's main one first. Old files have the samples in the dive itself.
    let (source, samples) = dive
        .children()
        .filter(|child| child.has_tag_name_of("divecomputer"))
        .chain([dive])
        .map(|node| (node, samples_of(node)))
        .find(|(_, samples)| samples.len() >= 2)
        .unwrap_or((dive, Vec::new()));
    // A computer only has its own start time if that differs from the dive's.
    let start = [source, dive].into_iter().find_map(|node| {
        let part = |name: &str| node.attribute(name).map(str::to_string);
        parse_start(&(part("date")?, part("time")?))
    });
    LoggedDive {
        number: dive.attribute("number").map(str::to_string).filter(|n| !n.is_empty()),
        start,
        samples,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(text: &str) -> Result<Vec<LoggedDive>, CoreError> {
        load_dives(text.as_bytes(), &HashMap::new())
    }

    fn start(dive: &LoggedDive) -> String {
        dive.start.unwrap().to_string()
    }

    const UDDF: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<!DOCTYPE uddf>
<uddf xmlns="http://www.streit.cc/uddf/3.2/" version="3.2.0"><profiledata><repetitiongroup id="r">
  <dive id="a">
    <informationbeforedive><divenumber>49</divenumber><datetime>2026-09-06T13:50:12Z</datetime></informationbeforedive>
    <samples>
      <waypoint><depth>0.0</depth><divetime>0</divetime><temperature>291.15</temperature>
        <tankpressure ref="stage">15000000</tankpressure><tankpressure ref="back">2.0E7</tankpressure></waypoint>
      <waypoint><depth>3.4</depth><divetime>10</divetime><heartrate>80</heartrate>
        <tankpressure ref="back">19900000</tankpressure></waypoint>
    </samples>
  </dive>
  <dive id="typed-in"><informationbeforedive><divenumber>50</divenumber></informationbeforedive></dive>
  <dive id="b">
    <informationbeforedive><datetime>2026-09-06T15:11:06+02:00</datetime></informationbeforedive>
    <samples>
      <waypoint><depth>2</depth><divetime>20</divetime><temperature>273.15</temperature></waypoint>
      <waypoint><depth>1</depth><divetime>10</divetime><temperature>273.15</temperature></waypoint>
    </samples>
  </dive>
</repetitiongroup></profiledata></uddf>"#;

    #[test]
    fn reads_uddf_and_converts_its_units() {
        let dives = load(UDDF).unwrap();
        assert_eq!(dives.len(), 2, "the dive without samples is left out");
        assert_eq!(dives[0].number.as_deref(), Some("49"));
        assert_eq!(start(&dives[0]), "2026-09-06 13:50:12");
        let [first, second] = &dives[0].samples[..] else {
            panic!()
        };
        assert_eq!((first.elapsed_sec, first.depth_m), (0.0, Some(0.0)));
        assert!((first.temp_c.unwrap() - 18.0).abs() < 1e-9);
        assert_eq!(first.pressure_bar, Some(150.0));
        assert_eq!((second.temp_c, second.heart_rate), (None, Some(80.0)));
        assert_eq!(second.pressure_bar, None, "another tank's pressure");

        assert_eq!(
            (dives[1].number.as_deref(), start(&dives[1]).as_str()),
            (None, "2026-09-06 15:11:06")
        );
        let times: Vec<f64> = dives[1].samples.iter().map(|s| s.elapsed_sec).collect();
        assert_eq!(times, [10.0, 20.0]);
        assert_eq!(
            dives[1].samples[0].temp_c, None,
            "0 degrees throughout is a placeholder"
        );
    }

    #[test]
    fn uddf_temperatures_in_the_wrong_unit_are_left_out() {
        let dives = load(&UDDF.replace("291.15", "18.0")).unwrap();
        assert_eq!(dives[0].samples[0].temp_c, None);
    }

    #[test]
    fn reads_subsurface_dives_in_and_out_of_trips() {
        let dives = load(
            r#"<divelog program='subsurface' version='3'>
<settings/><divesites><site uuid='1' name='Lake'/></divesites>
<dives>
<dive number='7' date='2026-09-05' time='10:00:00' duration='1:00 min'>
  <sample time='0:00 min' depth='1.0 m' /><sample time='0:30 min' depth='2.0 m' />
</dive>
<trip date='2026-09-06' time='09:00:00'>
<dive number='8' date='2026-09-06' time='14:00:00' duration='62:10 min'>
  <divecomputer model='Manual'/>
  <divecomputer model='Shearwater' date='2026-09-06' time='14:00:07'>
    <depth max='20.1 m' mean='9.0 m' />
    <sample time='0:10 min' depth='0.0 m' temp='18.5 C' pressure1='201.5 bar' pressure0='99.0 bar' heartbeat='80' />
    <sample time='62:10 min' depth='20.1 m' pressure0='98.0 bar' />
  </divecomputer>
  <divecomputer model='Backup'><sample time='0:01 min' depth='9 m'/><sample time='0:02 min' depth='9 m'/></divecomputer>
</dive>
</trip></dives></divelog>"#,
        )
        .unwrap();
        let numbers: Vec<_> = dives.iter().map(|dive| dive.number.as_deref().unwrap()).collect();
        assert_eq!(numbers, ["7", "8"]);
        assert_eq!(start(&dives[0]), "2026-09-05 10:00:00");
        assert_eq!(start(&dives[1]), "2026-09-06 14:00:07", "by the computer's own clock");
        let expected = DiveSample {
            elapsed_sec: 10.0,
            depth_m: Some(0.0),
            temp_c: Some(18.5),
            pressure_bar: Some(201.5),
            heart_rate: Some(80.0),
        };
        assert_eq!(dives[1].samples[0], expected);
        assert_eq!(dives[1].samples[1].elapsed_sec, 3730.0);
        assert_eq!(dives[1].samples[1].pressure_bar, None);
    }

    #[test]
    fn explains_xml_it_cannot_use() {
        let error = |text: &str| load(text).unwrap_err().to_string();
        assert!(error("<NonRealTimeMeta/>").contains("<NonRealTimeMeta>). Supported are UDDF and Subsurface"));
        assert!(error("<uddf><profiledata>").contains("damaged"));
        assert!(error("<divelog><dives><dive number='1'/></dives></divelog>").contains("no dives with samples"));
    }

    #[test]
    fn tells_dive_logs_from_other_xml_files() {
        assert!(is_dive_xml(UDDF.as_bytes()));
        assert!(is_dive_xml(b"\xEF\xBB\xBF<divelog program='subsurface'>"));
        assert!(!is_dive_xml(b"<?xml version='1.0'?><NonRealTimeMeta/>"));
        assert!(!is_dive_xml(b"sample time,depth\n"));
    }

    #[test]
    fn csv_still_works() {
        assert_eq!(
            load("\nsample time,depth\n0:01,1\n0:02,2\n").unwrap()[0].samples.len(),
            2
        );
    }
}
