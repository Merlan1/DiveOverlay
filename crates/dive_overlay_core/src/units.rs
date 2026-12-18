//! The units values are shown in. Everything is stored and calculated in
//! metric units; this is only applied when text is made from a number.

/// Which units the overlay, the subtitles and the depth graph use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnitSystem {
    /// m, °C and bar.
    #[default]
    Metric,
    /// ft, °F and psi.
    Imperial,
}

/// Every unit system, in menu order.
pub const UNIT_SYSTEMS: [UnitSystem; 2] = [UnitSystem::Metric, UnitSystem::Imperial];

const METERS_PER_FOOT: f64 = 0.3048;
const PSI_PER_BAR: f64 = 14.503_773_773;

pub fn feet_to_meters(feet: f64) -> f64 {
    feet * METERS_PER_FOOT
}

pub fn fahrenheit_to_celsius(fahrenheit: f64) -> f64 {
    (fahrenheit - 32.0) / 1.8
}

pub fn psi_to_bar(psi: f64) -> f64 {
    psi / PSI_PER_BAR
}

impl UnitSystem {
    pub fn parse(s: &str) -> Option<UnitSystem> {
        UNIT_SYSTEMS
            .into_iter()
            .find(|units| units.as_str().eq_ignore_ascii_case(s.trim()))
    }

    /// The name `parse` takes.
    pub fn as_str(self) -> &'static str {
        match self {
            UnitSystem::Metric => "metric",
            UnitSystem::Imperial => "imperial",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            UnitSystem::Metric => "Metric (m, C, bar)",
            UnitSystem::Imperial => "Imperial (ft, F, psi)",
        }
    }

    /// A depth as a number and its unit. Feet are small enough to go without
    /// a decimal, which is how dive computers show them.
    pub fn depth(self, meters: f64) -> (String, &'static str) {
        match self {
            UnitSystem::Metric => (format!("{meters:.1}"), "m"),
            UnitSystem::Imperial => (whole(meters / METERS_PER_FOOT), "ft"),
        }
    }

    pub fn temperature(self, celsius: f64) -> String {
        match self {
            UnitSystem::Metric => format!("{celsius:.1} C"),
            UnitSystem::Imperial => format!("{} F", whole(celsius * 1.8 + 32.0)),
        }
    }

    /// How fast the diver goes up (positive) or down, with the direction in
    /// words. Whole numbers: the depth readings behind it aren't any better.
    pub fn rate(self, up_m_per_min: f64) -> String {
        let (speed, unit) = match self {
            UnitSystem::Metric => (up_m_per_min, "m/min"),
            UnitSystem::Imperial => (up_m_per_min / METERS_PER_FOOT, "ft/min"),
        };
        let speed = speed.round();
        let direction = match speed {
            s if s > 0.0 => "Ascent",
            s if s < 0.0 => "Descent",
            _ => "Rate",
        };
        format!("{direction}: {:.0} {unit}", speed.abs())
    }

    pub fn pressure(self, bar: f64) -> String {
        match self {
            UnitSystem::Metric => format!("{bar:.0} bar"),
            UnitSystem::Imperial => format!("{} psi", whole(bar * PSI_PER_BAR)),
        }
    }
}

/// Rounded to a whole number, without the `-0` Rust prints for -0.4.
fn whole(value: f64) -> String {
    format!("{:.0}", value.round() + 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_for_display() {
        let imperial = UnitSystem::Imperial;
        assert_eq!(imperial.depth(30.48), ("100".to_string(), "ft"));
        assert_eq!(imperial.depth(-0.05), ("0".to_string(), "ft"));
        assert_eq!(imperial.temperature(20.0), "68 F");
        assert_eq!(imperial.pressure(200.0), "2901 psi");
        assert_eq!(imperial.rate(9.0), "Ascent: 30 ft/min");
        let metric = UnitSystem::Metric;
        assert_eq!(
            (metric.rate(-12.4), metric.rate(-0.4)),
            ("Descent: 12 m/min".into(), "Rate: 0 m/min".into())
        );
        assert_eq!(metric.depth(30.48), ("30.5".to_string(), "m"));
        assert_eq!(
            (metric.temperature(20.0), metric.pressure(200.0)),
            ("20.0 C".into(), "200 bar".into())
        );
    }

    #[test]
    fn reading_imperial_values_is_the_reverse() {
        assert!((feet_to_meters(100.0) - 30.48).abs() < 1e-9);
        assert!((fahrenheit_to_celsius(68.0) - 20.0).abs() < 1e-9);
        assert!((psi_to_bar(2900.7547546) - 200.0).abs() < 1e-6);
    }

    #[test]
    fn names_round_trip() {
        for units in UNIT_SYSTEMS {
            assert_eq!(UnitSystem::parse(units.as_str()), Some(units));
        }
        assert_eq!(UnitSystem::parse("feet"), None);
    }
}
