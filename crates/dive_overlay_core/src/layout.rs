//! Where the info box and the depth graph go, as fractions of the picture, so
//! that a layout looks the same at every resolution. Pure geometry: the
//! drawing in [`crate::overlay`] and the editor in the GUI both use it.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Horizontal {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vertical {
    Top,
    Middle,
    Bottom,
}

/// An edge, corner or the center of the picture, and how far from it. An
/// element that grows does so away from there, so it stays in the picture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Position {
    pub horizontal: Horizontal,
    pub vertical: Vertical,
    /// Distance from the left or right edge towards the middle, as a fraction
    /// of the picture's width. From the center, it's how far to the right.
    pub x: f64,
    /// The same for the height, and how far down from the middle.
    pub y: f64,
}

/// The positions with a name, in reading order.
pub const POSITIONS: [(&str, &str, Horizontal, Vertical); 9] = [
    ("top-left", "Top left", Horizontal::Left, Vertical::Top),
    ("top", "Top", Horizontal::Center, Vertical::Top),
    ("top-right", "Top right", Horizontal::Right, Vertical::Top),
    ("left", "Left", Horizontal::Left, Vertical::Middle),
    ("center", "Center", Horizontal::Center, Vertical::Middle),
    ("right", "Right", Horizontal::Right, Vertical::Middle),
    ("bottom-left", "Bottom left", Horizontal::Left, Vertical::Bottom),
    ("bottom", "Bottom", Horizontal::Center, Vertical::Bottom),
    ("bottom-right", "Bottom right", Horizontal::Right, Vertical::Bottom),
];

impl Position {
    /// One of `POSITIONS`, at the usual distance from the edges.
    pub fn at(horizontal: Horizontal, vertical: Vertical, margin: (f64, f64)) -> Position {
        Position {
            horizontal,
            vertical,
            x: if horizontal == Horizontal::Center {
                0.0
            } else {
                margin.0
            },
            y: if vertical == Vertical::Middle { 0.0 } else { margin.1 },
        }
    }

    /// Takes a name from `POSITIONS`, optionally followed by the distances in
    /// percent: `top-right:2,5`.
    pub fn parse(text: &str, margin: (f64, f64)) -> Option<Position> {
        let (name, distances) = match text.trim().split_once(':') {
            Some((name, distances)) => (name, Some(distances)),
            None => (text.trim(), None),
        };
        let (_, _, horizontal, vertical) = *POSITIONS.iter().find(|(known, ..)| known.eq_ignore_ascii_case(name))?;
        let mut position = Position::at(horizontal, vertical, margin);
        if let Some(distances) = distances {
            let (x, y) = distances.split_once(',')?;
            let fraction = |text: &str| {
                let percent = text.trim().parse::<f64>().ok()?;
                (-100.0..=100.0).contains(&percent).then_some(percent / 100.0)
            };
            (position.x, position.y) = (fraction(x)?, fraction(y)?);
        }
        Some(position)
    }

    /// What `parse` takes, always with the distances.
    pub fn name(&self) -> String {
        let percent = |fraction: f64| (fraction * 10_000.0).round() / 100.0;
        let (name, ..) = self.named();
        format!("{name}:{},{}", percent(self.x), percent(self.y))
    }

    /// The entry of `POSITIONS` this one is measured from.
    pub fn named(&self) -> (&'static str, &'static str, Horizontal, Vertical) {
        *POSITIONS
            .iter()
            .find(|(_, _, horizontal, vertical)| (*horizontal, *vertical) == (self.horizontal, self.vertical))
            .expect("every combination is listed")
    }

    /// The top left corner of an element of this size, inside the picture as
    /// far as it fits.
    fn place(&self, size: (f64, f64), frame: (u32, u32)) -> (i32, i32) {
        let along = |start: bool, end: bool, distance: f64, size: f64, frame: f64| {
            let position = if start {
                frame * distance
            } else if end {
                frame * (1.0 - distance) - size
            } else {
                (frame - size) / 2.0 + frame * distance
            };
            // 0.9 - 0.18 comes out a hair under 0.72.
            let pixel = (position.clamp(0.0, (frame - size).max(0.0)) + 1e-6) as i32;
            align_to_chroma_grid(pixel)
        };
        let (h, v) = (self.horizontal, self.vertical);
        (
            along(
                h == Horizontal::Left,
                h == Horizontal::Right,
                self.x,
                size.0,
                frame.0 as f64,
            ),
            along(
                v == Vertical::Top,
                v == Vertical::Bottom,
                self.y,
                size.1,
                frame.1 as f64,
            ),
        )
    }
}

/// Rounds a tile's placement down to an even coordinate.
///
/// 4:2:0 stores one chroma sample per 2x2 luma block, so a tile starting on
/// an odd row or column would straddle those blocks and its chroma would
/// bleed a pixel outside its own edges. Costs at most one pixel of position.
fn align_to_chroma_grid(value: i32) -> i32 {
    value & !1
}

/// One part of the overlay.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Element {
    pub position: Position,
    /// 1 is the usual size.
    pub scale: f64,
    /// Of the background only; text and curve are always solid.
    pub opacity: f64,
}

impl Element {
    pub const SCALE: std::ops::RangeInclusive<f64> = 0.5..=3.0;
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layout {
    pub info: Element,
    pub graph: Element,
}

impl Layout {
    /// Distances from the edges the named positions stand for.
    pub const INFO_MARGIN: (f64, f64) = (0.04, 0.06);
    pub const GRAPH_MARGIN: (f64, f64) = (0.04, 0.10);
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            info: Element {
                position: Position::at(Horizontal::Left, Vertical::Top, Self::INFO_MARGIN),
                scale: 1.0,
                opacity: 0.45,
            },
            graph: Element {
                position: Position::at(Horizontal::Left, Vertical::Bottom, Self::GRAPH_MARGIN),
                scale: 1.0,
                opacity: 0.35,
            },
        }
    }
}

/// A rectangle in picture pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Area {
    fn overlaps(&self, other: &Area) -> bool {
        self.x < other.x + other.width
            && other.x < self.x + self.width
            && self.y < other.y + other.height
            && other.y < self.y + self.height
    }

    fn fits(&self, frame: (u32, u32)) -> bool {
        self.x >= 0 && self.y >= 0 && self.x + self.width <= frame.0 as i32 && self.y + self.height <= frame.1 as i32
    }
}

/// Places both elements. The graph's size is passed unrounded, as a fraction
/// of a pixel decides where it goes.
///
/// If they would cover each other, the info box gives way: it changes its
/// size during a dive, and the graph would jump around with it.
pub(crate) fn arrange(
    layout: &Layout,
    info: Option<(u32, u32)>,
    graph: Option<(f64, f64)>,
    frame: (u32, u32),
) -> (Option<Area>, Option<Area>) {
    let area = |element: &Element, size: (f64, f64)| {
        let (x, y) = element.position.place(size, frame);
        Area {
            x,
            y,
            width: size.0 as i32,
            height: size.1 as i32,
        }
    };
    let graph = graph.map(|size| area(&layout.graph, size));
    let info = info.map(|(w, h)| area(&layout.info, (w as f64, h as f64)));
    let (Some(blocked), Some(wanted)) = (graph, info) else {
        return (info, graph);
    };
    if !wanted.overlaps(&blocked) {
        return (info, graph);
    }

    let gap = (frame.1 / 50) as i32;
    let above = Area {
        y: align_to_chroma_grid(blocked.y - gap - wanted.height),
        ..wanted
    };
    let below = Area {
        y: align_to_chroma_grid(blocked.y + blocked.height + gap + 1),
        ..wanted
    };
    let left = Area {
        x: align_to_chroma_grid(blocked.x - gap - wanted.width),
        ..wanted
    };
    let right = Area {
        x: align_to_chroma_grid(blocked.x + blocked.width + gap + 1),
        ..wanted
    };
    // Away from the edge both are at, or past the side if there's no room.
    let candidates = match (layout.graph.position.vertical, layout.graph.position.horizontal) {
        (Vertical::Top, Horizontal::Right) => [below, left, right, above],
        (Vertical::Top, _) => [below, right, left, above],
        (_, Horizontal::Right) => [above, left, right, below],
        _ => [above, right, left, below],
    };
    let free = candidates.into_iter().find(|area| area.fits(frame));
    (Some(free.unwrap_or(wanted)), graph)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAMES: [(u32, u32); 6] = [
        (1920, 1080),
        (3840, 2160),
        (5312, 2988),
        (1280, 720),
        (1080, 1920),
        (640, 480),
    ];

    /// The formulas the overlay was drawn with before it could be moved.
    #[test]
    fn the_default_is_where_it_always_was() {
        for frame in FRAMES {
            let (w, h) = (frame.0 as f64, frame.1 as f64);
            let (info, graph) = arrange(&Layout::default(), Some((200, 160)), Some((w * 0.32, h * 0.18)), frame);
            let (info, graph) = (info.unwrap(), graph.unwrap());
            let even = |value: f64| value as i32 & !1;
            assert_eq!((info.x, info.y), (even(w * 0.04), even(h * 0.06)), "{frame:?}");
            assert_eq!((graph.x, graph.y), (even(w * 0.04), even(h * 0.72)), "{frame:?}");
            assert_eq!((graph.width, graph.height), ((w * 0.32) as i32, (h * 0.18) as i32));
        }
    }

    #[test]
    fn elements_never_overlap_or_leave_the_picture() {
        for frame in FRAMES {
            for (_, _, h1, v1) in POSITIONS {
                for (_, _, h2, v2) in POSITIONS {
                    for scale in [0.5, 1.0, 1.5] {
                        let mut layout = Layout::default();
                        layout.info.position = Position::at(h1, v1, Layout::INFO_MARGIN);
                        layout.graph.position = Position::at(h2, v2, Layout::GRAPH_MARGIN);
                        let size = |w: f64, h: f64| (frame.0 as f64 * w * scale, frame.1 as f64 * h * scale);
                        let (info_w, info_h) = size(0.15, 0.25);
                        let info_size = (info_w as u32, info_h as u32);
                        let (info, graph) = arrange(&layout, Some(info_size), Some(size(0.32, 0.18)), frame);
                        let (info, graph) = (info.unwrap(), graph.unwrap());
                        let place = format!("{layout:?} {scale} {frame:?}: {info:?} {graph:?}");
                        assert!(!info.overlaps(&graph), "{place}");
                        assert!(info.fits(frame) && graph.fits(frame), "{place}");
                        assert!([info.x, info.y, graph.x, graph.y].iter().all(|v| v % 2 == 0), "{place}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_growing_box_keeps_its_distance_to_the_edge() {
        let mut layout = Layout::default();
        layout.info.position = Position::parse("bottom-right", Layout::INFO_MARGIN).unwrap();
        let corner = |size: (u32, u32)| {
            let area = arrange(&layout, Some(size), None, (1920, 1080)).0.unwrap();
            (area.x + area.width, area.y + area.height)
        };
        assert_eq!(corner((200, 100)), corner((400, 300)));
    }

    #[test]
    fn positions_read_back_what_they_write() {
        let parse = |text: &str| Position::parse(text, Layout::INFO_MARGIN);
        assert_eq!(parse("Top-Right"), parse("top-right:4,6"));
        assert_eq!(parse("center"), parse("center:0,0"));
        for text in ["top-left:4,6", "bottom:-12.5,3.25", "right:0,-40"] {
            assert_eq!(parse(text).unwrap().name(), text);
        }
        for text in ["", "middle", "top-left:4", "top:a,b", "top:NaN,0", "top:0,101"] {
            assert_eq!(parse(text), None, "{text}");
        }
    }
}
