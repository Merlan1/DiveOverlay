//! Everything a user can set, and how it's written down. The GUI keeps it
//! between sessions, and project files contain it.
//!
//! The JSON is written and read by hand rather than derived, so that one value
//! this version doesn't know costs that value, not the whole file. The values
//! have the same names as on the command line.

use std::ops::RangeInclusive;

use serde_json::{json, Map, Value};

use crate::layout::{Element, Layout, Position};
use crate::model::Field;
use crate::overlay::GraphStyle;
use crate::pipeline::{Codec, OutputMode, OutputResolution, Preset, ProcessingOptions, Quality};
use crate::units::UnitSystem;

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub options: ProcessingOptions,
    /// The style to go back to when the graph is switched on again.
    pub graph_style: GraphStyle,
    pub column_map: String,
    pub auto_sync: bool,
    /// Combine each dive's clips into one video.
    pub merge: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            options: ProcessingOptions {
                hw_accel: true,
                ..ProcessingOptions::default()
            },
            graph_style: GraphStyle::default(),
            column_map: String::new(),
            auto_sync: true,
            merge: false,
        }
    }
}

impl Settings {
    pub fn to_json(&self) -> Value {
        let options = &self.options;
        json!({
            "fields": options.fields.iter().map(Field::as_str).collect::<Vec<_>>(),
            "codec": options.codec.as_str(),
            "preset": options.preset.as_str(),
            "quality": options.quality.name(),
            "hw_accel": options.hw_accel,
            "resolution": options.resolution.as_str(),
            "mode": options.mode.as_str(),
            "interpolate": options.interpolate,
            "units": options.look.units.as_str(),
            "layout": layout_to_json(&options.look.layout),
            "show_graph": options.graph.is_some(),
            "graph_style": self.graph_style.as_str(),
            "column_map": self.column_map,
            "auto_sync": self.auto_sync,
            "merge": self.merge,
        })
    }

    /// Whatever is missing gets its default. So does anything that can't be
    /// used, which is also named in the returned list.
    pub fn from_json(json: &Value) -> (Self, Vec<String>) {
        let empty = Map::new();
        let mut reader = Reader {
            values: json.as_object().unwrap_or(&empty),
            unusable: Vec::new(),
        };
        let mut settings = Self::default();
        let options = &mut settings.options;

        reader.read("fields", &mut options.fields, |value| {
            let names = value.as_array()?.iter();
            names.map(|name| Field::parse(name.as_str()?)).collect()
        });
        reader.read_name("codec", &mut options.codec, Codec::parse);
        reader.read_name("preset", &mut options.preset, Preset::parse);
        reader.read_name("quality", &mut options.quality, Quality::parse);
        reader.read("hw_accel", &mut options.hw_accel, Value::as_bool);
        reader.read_name("resolution", &mut options.resolution, OutputResolution::parse);
        reader.read_name("mode", &mut options.mode, OutputMode::parse);
        reader.read("interpolate", &mut options.interpolate, Value::as_bool);
        reader.read_name("units", &mut options.look.units, UnitSystem::parse);
        reader.read_name("graph_style", &mut settings.graph_style, GraphStyle::parse);
        let layout = &mut options.look.layout;
        reader.read_element("info", &mut layout.info, Layout::INFO_MARGIN);
        reader.read_element("graph", &mut layout.graph, Layout::GRAPH_MARGIN);
        let mut show_graph = false;
        reader.read("show_graph", &mut show_graph, Value::as_bool);
        options.graph = show_graph.then_some(settings.graph_style);
        reader.read_name("column_map", &mut settings.column_map, |text| Some(text.to_string()));
        reader.read("auto_sync", &mut settings.auto_sync, Value::as_bool);
        reader.read("merge", &mut settings.merge, Value::as_bool);
        (settings, reader.unusable)
    }
}

/// Size and opacity are percentages, as everywhere the user sees them.
pub fn layout_to_json(layout: &Layout) -> Value {
    let element = |element: &Element| {
        json!({
            "position": element.position.name(),
            "size": (element.scale * 100.0).round(),
            "opacity": (element.opacity * 100.0).round(),
        })
    };
    json!({ "info": element(&layout.info), "graph": element(&layout.graph) })
}

/// The reverse of `layout_to_json`, with defaults for whatever can't be used.
pub fn layout_from_json(json: &Value) -> Layout {
    Settings::from_json(&json!({ "layout": json })).0.options.look.layout
}

/// A percentage within what's allowed, as a factor.
pub fn percent_to_factor(percent: f64, allowed: RangeInclusive<f64>) -> Option<f64> {
    Some(percent / 100.0).filter(|factor| allowed.contains(factor))
}

struct Reader<'a> {
    values: &'a Map<String, Value>,
    unusable: Vec<String>,
}

impl Reader<'_> {
    fn read<T>(&mut self, key: &str, target: &mut T, parse: impl FnOnce(&Value) -> Option<T>) {
        let Some(value) = self.values.get(key) else { return };
        match parse(value) {
            Some(parsed) => *target = parsed,
            None => self.unusable.push(format!("{key}: {value}")),
        }
    }

    /// Reads one part of the `layout` object.
    fn read_element(&mut self, part: &str, element: &mut Element, margin: (f64, f64)) {
        let Some(json) = self.values.get("layout").and_then(|layout| layout.get(part)) else {
            return;
        };
        let mut unusable = |key: &str, value: &Value| self.unusable.push(format!("layout {part} {key}: {value}"));
        if let Some(value) = json.get("position") {
            match value.as_str().and_then(|text| Position::parse(text, margin)) {
                Some(position) => element.position = position,
                None => unusable("position", value),
            }
        }
        for (key, target, allowed) in [
            ("size", &mut element.scale, Element::SCALE),
            ("opacity", &mut element.opacity, 0.0..=1.0),
        ] {
            let Some(value) = json.get(key) else { continue };
            match value.as_f64().and_then(|percent| percent_to_factor(percent, allowed)) {
                Some(factor) => *target = factor,
                None => unusable(key, value),
            }
        }
    }

    fn read_name<T>(&mut self, key: &str, target: &mut T, parse: impl FnOnce(&str) -> Option<T>) {
        self.read(key, target, |value| parse(value.as_str()?));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::Look;

    fn unusual() -> Settings {
        Settings {
            options: ProcessingOptions {
                fields: vec![Field::Depth, Field::Time],
                codec: Codec::H265,
                preset: Preset::Slow,
                quality: Quality::Crf(21),
                hw_accel: false,
                graph: Some(GraphStyle::Dot),
                mode: OutputMode::Subtitles,
                interpolate: true,
                look: Look {
                    units: UnitSystem::Imperial,
                    layout: Layout {
                        info: Element {
                            position: Position::parse("right:3.5,-10", (0.0, 0.0)).unwrap(),
                            scale: 1.35,
                            opacity: 0.0,
                        },
                        ..Layout::default()
                    },
                },
                resolution: OutputResolution::Uhd4k,
                excerpt: None,
            },
            graph_style: GraphStyle::Dot,
            column_map: "time=when".to_string(),
            auto_sync: false,
            merge: true,
        }
    }

    #[test]
    fn everything_survives_saving() {
        for settings in [Settings::default(), unusual()] {
            let text = settings.to_json().to_string();
            let read = Settings::from_json(&serde_json::from_str(&text).unwrap());
            assert_eq!(read, (settings, Vec::new()));
        }
    }

    #[test]
    fn unusable_values_cost_only_themselves() {
        let mut json = unusual().to_json();
        json["codec"] = json!("av2");
        json["merge"] = json!("maybe");
        json["fields"] = json!(["depth", "mood"]);
        json["from_the_future"] = json!(1);
        json["layout"]["graph"]["size"] = json!(9000);
        let (settings, unusable) = Settings::from_json(&json);
        let expected = Settings {
            merge: false,
            options: ProcessingOptions {
                codec: Codec::Auto,
                fields: ProcessingOptions::default().fields,
                ..unusual().options
            },
            ..unusual()
        };
        assert_eq!(settings, expected);
        assert_eq!(
            unusable,
            [
                "fields: [\"depth\",\"mood\"]",
                "codec: \"av2\"",
                "layout graph size: 9000",
                "merge: \"maybe\""
            ]
        );
        assert_eq!(Settings::from_json(&json!("nonsense")).0, Settings::default());
    }
}
