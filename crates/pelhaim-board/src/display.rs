use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};

use crate::color::Rgba;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct P {
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct R {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl R {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

#[derive(Clone, PartialEq, Debug, Serialize)]
pub enum Prim {
    Rect {
        r: R,
        color: Rgba,
        aa: bool,
    },
    Seg {
        a: P,
        b: P,
        width: f32,
        color: Rgba,
    },
    Tri {
        p: [P; 3],
        color: Rgba,
    },
    Clip(R),
    Unclip,
    /// Normal lettering (spec §4): one line from the top-left of `r`, clipped to `r`.
    Text {
        r: R,
        text: String,
        style: TextStyle,
    },
}

/// The board lays text out with a fixed advance (`MONO_ADVANCE` × size), so scrolling and
/// clipping need no shaping here; the GPU crate checks it against the bundled font.
pub const MONO_ADVANCE: f32 = 0.6;
/// Line height as a multiple of the size.
pub const TEXT_LINE: f32 = 1.3;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct TextStyle {
    pub size: f32,
    pub color: Rgba,
    pub mono: bool,
}

impl TextStyle {
    pub fn advance(&self) -> f32 {
        self.size * MONO_ADVANCE
    }

    pub fn line_height(&self) -> f32 {
        self.size * TEXT_LINE
    }
}

impl Serialize for TextStyle {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut st = s.serialize_struct("TextStyle", 3)?;
        st.serialize_field("size", &r2(self.size))?;
        st.serialize_field("color", &self.color)?;
        st.serialize_field("mono", &self.mono)?;
        st.end()
    }
}

#[derive(Default, Serialize, Clone, PartialEq, Debug)]
pub struct DisplayList {
    pub prims: Vec<Prim>,
}

// Rounded to 0.01 so snapshots match across macOS and Linux libm; `+ 0.0` turns -0.0 into 0.0.
fn r2(v: f32) -> f32 {
    (v * 100.0).round() / 100.0 + 0.0
}

impl Serialize for P {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut st = s.serialize_struct("P", 2)?;
        st.serialize_field("x", &r2(self.x))?;
        st.serialize_field("y", &r2(self.y))?;
        st.end()
    }
}

impl Serialize for R {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut st = s.serialize_struct("R", 4)?;
        st.serialize_field("x", &r2(self.x))?;
        st.serialize_field("y", &r2(self.y))?;
        st.serialize_field("w", &r2(self.w))?;
        st.serialize_field("h", &r2(self.h))?;
        st.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coords_serialize_rounded() {
        let j = serde_json::to_string(&P { x: 1.23456, y: 2.0 }).unwrap();
        assert_eq!(j, "{\"x\":1.23,\"y\":2.0}");
    }

    #[test]
    fn rect_serializes_rounded() {
        let j = serde_json::to_string(&R {
            x: 0.005,
            y: -3.14567,
            w: 10.0,
            h: 7.999,
        })
        .unwrap();
        assert_eq!(j, "{\"x\":0.01,\"y\":-3.15,\"w\":10.0,\"h\":8.0}");
    }

    #[test]
    fn text_prim_serializes_rounded() {
        let p = Prim::Text {
            r: R {
                x: 1.004,
                y: 2.0,
                w: 30.0,
                h: 13.0,
            },
            text: "+ a".into(),
            style: TextStyle {
                size: 10.001,
                color: Rgba([1, 2, 3, 255]),
                mono: true,
            },
        };
        let j = serde_json::to_string(&p).unwrap();
        let c = serde_json::to_string(&Rgba([1, 2, 3, 255])).unwrap();
        assert_eq!(
            j,
            format!(
                "{{\"Text\":{{\"r\":{{\"x\":1.0,\"y\":2.0,\"w\":30.0,\"h\":13.0}},\"text\":\"+ a\",\"style\":{{\"size\":10.0,\"color\":{c},\"mono\":true}}}}}}"
            )
        );
    }

    #[test]
    fn display_list_serializes() {
        let dl = DisplayList {
            prims: vec![
                Prim::Clip(R {
                    x: 0.0,
                    y: 0.0,
                    w: 1.0,
                    h: 1.0,
                }),
                Prim::Unclip,
            ],
        };
        let j = serde_json::to_string(&dl).unwrap();
        assert_eq!(
            j,
            "{\"prims\":[{\"Clip\":{\"x\":0.0,\"y\":0.0,\"w\":1.0,\"h\":1.0}},\"Unclip\"]}"
        );
    }
}
