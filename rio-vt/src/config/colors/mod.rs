pub mod defaults;
pub mod term;

use defaults::*;
use serde::Serialize;
use serde::{de, Deserialize};
use std::ops::Mul;

// `ColorWGPU` is the legacy name; `rio_graphics::Color` is the actual
// type now (mirrors `wgpu::Color`'s shape, but doesn't drag wgpu
// into the dep tree on Linux/macOS native builds).
pub type ColorWGPU = rio_graphics::Color;
pub type ColorArray = [f32; 4];
pub type ColorComposition = (ColorArray, ColorWGPU);

#[derive(Debug, Default, Copy, Clone, Eq, PartialEq, Hash)]
pub struct ColorRgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Mul<f32> for ColorRgb {
    type Output = ColorRgb;

    fn mul(self, rhs: f32) -> ColorRgb {
        let result = ColorRgb {
            r: (f32::from(self.r) * rhs).clamp(0.0, 255.0) as u8,
            g: (f32::from(self.g) * rhs).clamp(0.0, 255.0) as u8,
            b: (f32::from(self.b) * rhs).clamp(0.0, 255.0) as u8,
        };

        tracing::trace!(
            "Scaling ColorRgb by {} from {:?} to {:?}",
            rhs,
            self,
            result
        );
        result
    }
}

impl From<&ColorRgb> for ColorArray {
    fn from(color: &ColorRgb) -> ColorArray {
        color.to_arr()
    }
}

impl ColorRgb {
    pub fn from_color_arr(arr: ColorArray) -> ColorRgb {
        ColorRgb {
            r: (arr[0] * 255.0) as u8,
            g: (arr[1] * 255.0) as u8,
            b: (arr[2] * 255.0) as u8,
        }
    }

    pub fn to_arr(&self) -> ColorArray {
        ColorBuilder::from_rgb(*self, Format::SRGB0_1).to_arr()
    }

    pub fn to_arr_with_dim(&self) -> ColorArray {
        let r = (self.r as f32 * 0.66) as u8;
        let g = (self.g as f32 * 0.66) as u8;
        let b = (self.b as f32 * 0.66) as u8;
        let temp_dim_self = Self { r, g, b };
        ColorBuilder::from_rgb(temp_dim_self, Format::SRGB0_1).to_arr()
    }

    pub fn to_wgpu(&self) -> ColorWGPU {
        ColorBuilder::from_rgb(*self, Format::SRGB0_1).to_wgpu()
    }

    pub fn to_composition(&self) -> ColorComposition {
        let arr = self.to_arr();
        let wgpu = self.to_wgpu();
        (arr, wgpu)
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Format {
    SRGB0_255,
    SRGB0_1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnsiColor {
    Named(NamedColor),
    Spec(ColorRgb),
    Indexed(u8),
}

#[derive(Debug, Copy, Deserialize, PartialEq, Clone)]
pub struct Colors {
    #[serde(
        deserialize_with = "deserialize_to_composition",
        default = "defaults::background"
    )]
    /// Background is a special color type called ColorComposition
    /// ColorComposition type is (ColorArray, ColorWGPU)
    /// See more in colors definition
    pub background: ColorComposition,
    #[serde(
        deserialize_with = "deserialize_to_arr",
        default = "defaults::foreground"
    )]
    pub foreground: ColorArray,
    #[serde(deserialize_with = "deserialize_to_arr", default = "defaults::blue")]
    pub blue: ColorArray,
    #[serde(deserialize_with = "deserialize_to_arr", default = "defaults::green")]
    pub green: ColorArray,
    #[serde(deserialize_with = "deserialize_to_arr", default = "defaults::red")]
    pub red: ColorArray,
    #[serde(deserialize_with = "deserialize_to_arr", default = "defaults::yellow")]
    pub yellow: ColorArray,
    #[serde(
        deserialize_with = "deserialize_to_arr",
        default = "defaults::tabs_active",
        rename = "tabs-active"
    )]
    pub tabs_active: ColorArray,
    #[serde(default = "defaults::cursor", deserialize_with = "deserialize_to_arr")]
    pub cursor: ColorArray,
    #[serde(
        default = "defaults::vi_cursor",
        rename = "vi-cursor",
        deserialize_with = "deserialize_to_arr"
    )]
    pub vi_cursor: ColorArray,
    #[serde(default = "defaults::black", deserialize_with = "deserialize_to_arr")]
    pub black: ColorArray,
    #[serde(default = "defaults::cyan", deserialize_with = "deserialize_to_arr")]
    pub cyan: ColorArray,
    #[serde(default = "defaults::magenta", deserialize_with = "deserialize_to_arr")]
    pub magenta: ColorArray,
    #[serde(default = "defaults::tabs", deserialize_with = "deserialize_to_arr")]
    pub tabs: ColorArray,
    #[serde(default = "defaults::white", deserialize_with = "deserialize_to_arr")]
    pub white: ColorArray,
    #[serde(
        default = "Option::default",
        deserialize_with = "deserialize_to_arr_opt",
        rename = "dim-black"
    )]
    pub dim_black: Option<ColorArray>,
    #[serde(
        default = "Option::default",
        deserialize_with = "deserialize_to_arr_opt",
        rename = "dim-blue"
    )]
    pub dim_blue: Option<ColorArray>,
    #[serde(
        default = "Option::default",
        deserialize_with = "deserialize_to_arr_opt",
        rename = "dim-cyan"
    )]
    pub dim_cyan: Option<ColorArray>,
    #[serde(
        default = "Option::default",
        deserialize_with = "deserialize_to_arr_opt",
        rename = "dim-foreground"
    )]
    pub dim_foreground: Option<ColorArray>,
    #[serde(
        default = "Option::default",
        deserialize_with = "deserialize_to_arr_opt",
        rename = "dim-green"
    )]
    pub dim_green: Option<ColorArray>,
    #[serde(
        default = "Option::default",
        deserialize_with = "deserialize_to_arr_opt",
        rename = "dim-magenta"
    )]
    pub dim_magenta: Option<ColorArray>,
    #[serde(
        default = "Option::default",
        deserialize_with = "deserialize_to_arr_opt",
        rename = "dim-red"
    )]
    pub dim_red: Option<ColorArray>,
    #[serde(
        default = "Option::default",
        deserialize_with = "deserialize_to_arr_opt",
        rename = "dim-white"
    )]
    pub dim_white: Option<ColorArray>,
    #[serde(
        default = "Option::default",
        deserialize_with = "deserialize_to_arr_opt",
        rename = "dim-yellow"
    )]
    pub dim_yellow: Option<ColorArray>,
    #[serde(
        default = "default_light_black",
        deserialize_with = "deserialize_to_arr",
        rename = "light-black"
    )]
    pub light_black: ColorArray,
    #[serde(
        default = "default_light_blue",
        deserialize_with = "deserialize_to_arr",
        rename = "light-blue"
    )]
    pub light_blue: ColorArray,
    #[serde(
        default = "default_light_cyan",
        deserialize_with = "deserialize_to_arr",
        rename = "light-cyan"
    )]
    pub light_cyan: ColorArray,
    #[serde(
        default = "Option::default",
        deserialize_with = "deserialize_to_arr_opt",
        rename = "light-foreground"
    )]
    pub light_foreground: Option<ColorArray>,
    #[serde(
        default = "default_light_green",
        deserialize_with = "deserialize_to_arr",
        rename = "light-green"
    )]
    pub light_green: ColorArray,
    #[serde(
        default = "default_light_magenta",
        deserialize_with = "deserialize_to_arr",
        rename = "light-magenta"
    )]
    pub light_magenta: ColorArray,
    #[serde(
        default = "default_light_red",
        deserialize_with = "deserialize_to_arr",
        rename = "light-red"
    )]
    pub light_red: ColorArray,
    #[serde(
        default = "default_light_white",
        deserialize_with = "deserialize_to_arr",
        rename = "light-white"
    )]
    pub light_white: ColorArray,
    #[serde(
        default = "default_light_yellow",
        deserialize_with = "deserialize_to_arr",
        rename = "light-yellow"
    )]
    pub light_yellow: ColorArray,
    #[serde(
        default = "defaults::selection_background",
        deserialize_with = "deserialize_to_arr",
        rename = "selection-background"
    )]
    pub selection_background: ColorArray,
    #[serde(
        default = "defaults::selection_foreground",
        deserialize_with = "deserialize_to_arr",
        rename = "selection-foreground"
    )]
    pub selection_foreground: ColorArray,
    #[serde(default = "defaults::split", deserialize_with = "deserialize_to_arr")]
    pub split: ColorArray,
    #[serde(
        default = "defaults::split_active",
        deserialize_with = "deserialize_to_arr",
        rename = "split-active"
    )]
    pub split_active: ColorArray,
    #[serde(
        default = "defaults::search_match_background",
        deserialize_with = "deserialize_to_arr",
        rename = "search-match-background"
    )]
    pub search_match_background: ColorArray,
    #[serde(
        default = "defaults::search_match_foreground",
        deserialize_with = "deserialize_to_arr",
        rename = "search-match-foreground"
    )]
    pub search_match_foreground: ColorArray,
    #[serde(
        default = "defaults::search_focused_match_background",
        deserialize_with = "deserialize_to_arr",
        rename = "search-focused-match-background"
    )]
    pub search_focused_match_background: ColorArray,
    #[serde(
        default = "defaults::search_focused_match_foreground",
        deserialize_with = "deserialize_to_arr",
        rename = "search-focused-match-foreground"
    )]
    pub search_focused_match_foreground: ColorArray,
    #[serde(
        default = "defaults::hint_foreground",
        deserialize_with = "deserialize_to_arr",
        rename = "hint-foreground"
    )]
    pub hint_foreground: ColorArray,
    #[serde(
        default = "defaults::hint_background",
        deserialize_with = "deserialize_to_arr",
        rename = "hint-background"
    )]
    pub hint_background: ColorArray,
}

impl Default for Colors {
    fn default() -> Colors {
        Colors {
            background: defaults::background(),
            foreground: defaults::foreground(),
            blue: defaults::blue(),
            green: defaults::green(),
            red: defaults::red(),
            yellow: defaults::yellow(),
            tabs: defaults::tabs(),
            tabs_active: defaults::tabs_active(),
            cursor: defaults::cursor(),
            split: defaults::split(),
            split_active: defaults::split_active(),
            vi_cursor: defaults::vi_cursor(),
            black: defaults::black(),
            cyan: defaults::cyan(),
            magenta: defaults::magenta(),
            white: defaults::white(),
            dim_black: None,
            dim_blue: None,
            dim_cyan: None,
            dim_foreground: None,
            dim_green: None,
            dim_magenta: None,
            dim_red: None,
            dim_white: None,
            dim_yellow: None,
            light_black: default_light_black(),
            light_blue: default_light_blue(),
            light_cyan: default_light_cyan(),
            light_foreground: None,
            light_green: default_light_green(),
            light_magenta: default_light_magenta(),
            light_red: default_light_red(),
            light_white: default_light_white(),
            light_yellow: default_light_yellow(),
            selection_background: defaults::selection_background(),
            selection_foreground: defaults::selection_foreground(),
            search_match_background: defaults::search_match_background(),
            search_match_foreground: defaults::search_match_foreground(),
            search_focused_match_background: defaults::search_focused_match_background(),
            search_focused_match_foreground: defaults::search_focused_match_foreground(),
            hint_foreground: defaults::hint_foreground(),
            hint_background: defaults::hint_background(),
        }
    }
}

pub fn hex_to_color_arr(s: &str) -> ColorArray {
    ColorBuilder::from_hex(s.to_string(), Format::SRGB0_1)
        .unwrap_or_default()
        .to_arr()
}

pub fn hex_to_color_wgpu(s: &str) -> ColorWGPU {
    ColorBuilder::from_hex(s.to_string(), Format::SRGB0_1)
        .unwrap_or_default()
        .to_wgpu()
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, PartialOrd, Ord, Hash)]
pub enum NamedColor {
    /// Black.
    Black = 0,
    /// Red.
    Red,
    /// Green.
    Green,
    /// Yellow.
    Yellow,
    /// Blue.
    Blue,
    /// Magenta.
    Magenta,
    /// Cyan.
    Cyan,
    /// White.
    White,
    /// Bright black.
    LightBlack,
    /// Light red.
    LightRed,
    /// Light green.
    LightGreen,
    /// Light yellow.
    LightYellow,
    /// Light blue.
    LightBlue,
    /// Light magenta.
    LightMagenta,
    /// Light cyan.
    LightCyan,
    /// Light white.
    LightWhite,
    /// The foreground color.
    Foreground = 256,
    /// The background color.
    Background,
    /// Color for the cursor itself.
    Cursor,
    /// Dim black.
    DimBlack,
    /// Dim red.
    DimRed,
    /// Dim green.
    DimGreen,
    /// Dim yellow.
    DimYellow,
    /// Dim blue.
    DimBlue,
    /// Dim magenta.
    DimMagenta,
    /// Dim cyan.
    DimCyan,
    /// Dim white.
    DimWhite,
    /// The bright foreground color.
    LightForeground,
    /// Dim foreground.
    DimForeground,
}

impl NamedColor {
    #[must_use]
    pub fn to_light(self) -> Self {
        match self {
            NamedColor::Foreground => NamedColor::LightForeground,
            NamedColor::Black => NamedColor::LightBlack,
            NamedColor::Red => NamedColor::LightRed,
            NamedColor::Green => NamedColor::LightGreen,
            NamedColor::Yellow => NamedColor::LightYellow,
            NamedColor::Blue => NamedColor::LightBlue,
            NamedColor::Magenta => NamedColor::LightMagenta,
            NamedColor::Cyan => NamedColor::LightCyan,
            NamedColor::White => NamedColor::LightWhite,
            NamedColor::DimForeground => NamedColor::Foreground,
            NamedColor::DimBlack => NamedColor::Black,
            NamedColor::DimRed => NamedColor::Red,
            NamedColor::DimGreen => NamedColor::Green,
            NamedColor::DimYellow => NamedColor::Yellow,
            NamedColor::DimBlue => NamedColor::Blue,
            NamedColor::DimMagenta => NamedColor::Magenta,
            NamedColor::DimCyan => NamedColor::Cyan,
            NamedColor::DimWhite => NamedColor::White,
            val => val,
        }
    }

    #[must_use]
    pub fn to_dim(self) -> Self {
        match self {
            NamedColor::Black => NamedColor::DimBlack,
            NamedColor::Red => NamedColor::DimRed,
            NamedColor::Green => NamedColor::DimGreen,
            NamedColor::Yellow => NamedColor::DimYellow,
            NamedColor::Blue => NamedColor::DimBlue,
            NamedColor::Magenta => NamedColor::DimMagenta,
            NamedColor::Cyan => NamedColor::DimCyan,
            NamedColor::White => NamedColor::DimWhite,
            NamedColor::Foreground => NamedColor::DimForeground,
            NamedColor::LightBlack => NamedColor::Black,
            NamedColor::LightRed => NamedColor::Red,
            NamedColor::LightGreen => NamedColor::Green,
            NamedColor::LightYellow => NamedColor::Yellow,
            NamedColor::LightBlue => NamedColor::Blue,
            NamedColor::LightMagenta => NamedColor::Magenta,
            NamedColor::LightCyan => NamedColor::Cyan,
            NamedColor::LightWhite => NamedColor::White,
            NamedColor::LightForeground => NamedColor::Foreground,
            val => val,
        }
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize, Clone, Copy)]
pub struct ColorBuilder {
    pub red: f64,
    pub green: f64,
    pub blue: f64,
    pub alpha: f64,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, Clone, Copy)]
pub struct ColorBuilder8Bits {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
    pub alpha: u8,
}

impl ColorBuilder8Bits {
    pub fn transform_to_color_arr(red: u8, green: u8, blue: u8, alpha: u8) -> ColorArray {
        [red as f32, green as f32, blue as f32, alpha as f32]
    }
}

impl ColorBuilder {
    #[allow(dead_code)]
    fn new(red: f64, green: f64, blue: f64, alpha: f64) -> Self {
        Self {
            red,
            green,
            blue,
            alpha,
        }
    }

    pub fn from_hex(hex: String, conversion_type: Format) -> Result<Self, String> {
        let bytes = hex.as_bytes();
        if bytes.iter().any(|b| *b != b'#' && !b.is_ascii_hexdigit()) {
            return Err(String::from("Error: Character is not valid"));
        }

        let digits = bytes.strip_prefix(b"#").unwrap_or(bytes);
        let parsed = match *digits {
            [r1, r2, g1, g2, b1, b2] => (
                parse_hex_byte(r1, r2),
                parse_hex_byte(g1, g2),
                parse_hex_byte(b1, b2),
                Some(None),
            ),
            [r1, r2, g1, g2, b1, b2, a1, a2] => (
                parse_hex_byte(r1, r2),
                parse_hex_byte(g1, g2),
                parse_hex_byte(b1, b2),
                parse_hex_byte(a1, a2).map(Some),
            ),
            _ => return Err(String::from("Error: Hex String size is not valid")),
        };

        let (Some(r), Some(g), Some(b), Some(alpha_byte)) = parsed else {
            return Err(String::from("Error: Hex String size is not valid"));
        };

        let alpha = match alpha_byte {
            Some(a) => f64::from(a) / 255.0,
            None => 1.0,
        };

        match conversion_type {
            Format::SRGB0_1 => Ok(Self {
                red: f64::from(r) / 255.0,
                green: f64::from(g) / 255.0,
                blue: f64::from(b) / 255.0,
                alpha,
            }),
            Format::SRGB0_255 => Ok(Self {
                red: f64::from(r),
                green: f64::from(g),
                blue: f64::from(b),
                alpha,
            }),
        }
    }

    pub fn from_rgb(rgb: ColorRgb, conversion_type: Format) -> Self {
        match conversion_type {
            Format::SRGB0_1 => Self {
                red: (rgb.r as f64) / 255.0,
                green: (rgb.g as f64) / 255.0,
                blue: (rgb.b as f64) / 255.0,
                alpha: 1.0,
            },
            Format::SRGB0_255 => Self {
                red: (rgb.r as f64),
                green: (rgb.g as f64),
                blue: (rgb.b as f64),
                alpha: 1.0,
            },
        }
    }

    pub fn to_wgpu(&self) -> rio_graphics::Color {
        rio_graphics::Color {
            r: self.red,
            g: self.green,
            b: self.blue,
            a: self.alpha,
        }
    }

    pub fn sub_alpha(&mut self, alpha: f64) -> &mut Self {
        self.alpha -= alpha;
        self
    }

    pub fn to_arr(&self) -> ColorArray {
        [
            self.red as f32,
            self.green as f32,
            self.blue as f32,
            self.alpha as f32,
        ]
    }

    pub fn format_string(&self) -> String {
        std::format!(
            "r: {:?}, g: {:?}, b: {:?}, a: {:?}",
            self.red,
            self.green,
            self.blue,
            self.alpha
        )
    }
}

#[inline]
fn parse_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[inline]
fn parse_hex_byte(hi: u8, lo: u8) -> Option<u8> {
    Some((parse_hex_nibble(hi)? << 4) | parse_hex_nibble(lo)?)
}

impl Default for ColorBuilder {
    // #000000 Color Hex Black #000
    fn default() -> Self {
        Self {
            red: 0.0,
            green: 0.0,
            blue: 0.0,
            alpha: 1.0,
        }
    }
}

impl std::fmt::Display for ColorBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        std::fmt::Display::fmt(&self.format_string(), f)
    }
}

pub fn deserialize_to_wgpu<'de, D>(deserializer: D) -> Result<ColorWGPU, D::Error>
where
    D: de::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    match ColorBuilder::from_hex(s, Format::SRGB0_1) {
        Ok(color) => Ok(color.to_wgpu()),
        Err(e) => Err(serde::de::Error::custom(e)),
    }
}

pub fn deserialize_to_composition<'de, D>(
    deserializer: D,
) -> Result<ColorComposition, D::Error>
where
    D: de::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    match ColorBuilder::from_hex(s, Format::SRGB0_1) {
        Ok(color) => Ok((color.to_arr(), color.to_wgpu())),
        Err(e) => Err(serde::de::Error::custom(e)),
    }
}

pub fn deserialize_to_arr<'de, D>(deserializer: D) -> Result<ColorArray, D::Error>
where
    D: de::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    match ColorBuilder::from_hex(s, Format::SRGB0_1) {
        Ok(color) => Ok(color.to_arr()),
        Err(e) => Err(serde::de::Error::custom(e)),
    }
}

pub fn deserialize_to_arr_opt<'de, D>(
    deserializer: D,
) -> Result<Option<ColorArray>, D::Error>
where
    D: de::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    match ColorBuilder::from_hex(s, Format::SRGB0_1) {
        Ok(color) => Ok(Some(color.to_arr())),
        Err(e) => Err(serde::de::Error::custom(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_conversion_from_hex_invalid_character() {
        let invalid_character_color = match ColorBuilder::from_hex(
            String::from("#invalid-color"),
            Format::SRGB0_255,
        ) {
            Ok(d) => d.to_string(),
            Err(e) => e,
        };

        assert_eq!(invalid_character_color, "Error: Character is not valid");
    }

    #[test]
    fn test_default_as_black() {
        let default_color: ColorBuilder = ColorBuilder::default();

        assert_eq!(
            ColorBuilder {
                red: 0.0,
                green: 0.0,
                blue: 0.0,
                alpha: 1.0,
            },
            default_color
        );
    }

    #[test]
    fn test_conversion_from_hex_invalid_size() {
        let invalid_invalid_size =
            match ColorBuilder::from_hex(String::from("abc"), Format::SRGB0_255) {
                Ok(d) => d.to_string(),
                Err(e) => e,
            };

        assert_eq!(invalid_invalid_size, "Error: Hex String size is not valid");
    }

    #[test]
    fn test_conversion_from_hex_sgb_255() {
        let color: rio_graphics::Color =
            ColorBuilder::from_hex(String::from("#151515"), Format::SRGB0_1)
                .unwrap()
                .to_wgpu();
        assert_eq!(
            color,
            ColorWGPU {
                r: 0.08235294117647059,
                g: 0.08235294117647059,
                b: 0.08235294117647059,
                a: 1.0
            }
        );

        let color =
            ColorBuilder::from_hex(String::from("#FFFFFF"), Format::SRGB0_1).unwrap();
        assert_eq!(
            color,
            ColorBuilder {
                red: 1.0,
                green: 1.0,
                blue: 1.0,
                alpha: 1.0
            }
        );
    }

    #[test]
    fn test_conversion_from_hex_sgb_1() {
        let color: rio_graphics::Color =
            ColorBuilder::from_hex(String::from("#151515"), Format::SRGB0_255)
                .unwrap()
                .to_wgpu();
        assert_eq!(
            color,
            ColorWGPU {
                r: 21.0,
                g: 21.0,
                b: 21.0,
                a: 1.0
            }
        );

        let color =
            ColorBuilder::from_hex(String::from("#FFFFFF"), Format::SRGB0_255).unwrap();
        assert_eq!(
            color,
            ColorBuilder {
                red: 255.0,
                green: 255.0,
                blue: 255.0,
                alpha: 1.0
            }
        );
    }

    #[test]
    fn test_conversion_from_gray_hex_with_alpha() {
        let color_with_alpha =
            ColorBuilder::from_hex(String::from("#15151580"), Format::SRGB0_255).unwrap();
        assert_eq!(
            color_with_alpha,
            ColorBuilder {
                red: 21.0,
                green: 21.0,
                blue: 21.0,
                alpha: 128.0 / 255.0
            }
        );

        let color_with_alpha_srgb0_1 =
            ColorBuilder::from_hex(String::from("#15151580"), Format::SRGB0_1).unwrap();
        assert_eq!(
            color_with_alpha_srgb0_1,
            ColorBuilder {
                red: 21.0 / 255.0,
                green: 21.0 / 255.0,
                blue: 21.0 / 255.0,
                alpha: 128.0 / 255.0
            }
        );
    }

    #[test]
    fn test_conversion_from_teal_hex_with_alpha() {
        let color_with_alpha =
            ColorBuilder::from_hex(String::from("#06a49b99"), Format::SRGB0_255).unwrap();
        assert_eq!(
            color_with_alpha,
            ColorBuilder {
                red: 6.0,
                green: 164.0,
                blue: 155.0,
                alpha: 153.0 / 255.0
            }
        );

        let color_with_alpha_srgb0_1 =
            ColorBuilder::from_hex(String::from("#06a49b99"), Format::SRGB0_1).unwrap();
        assert_eq!(
            color_with_alpha_srgb0_1,
            ColorBuilder {
                red: 6.0 / 255.0,
                green: 164.0 / 255.0,
                blue: 155.0 / 255.0,
                alpha: 153.0 / 255.0
            }
        );
    }

    #[test]
    fn test_from_hex_valid_table() {
        let cases: &[(&str, u8, u8, u8, Option<u8>)] = &[
            ("#151515", 0x15, 0x15, 0x15, None),
            ("151515", 0x15, 0x15, 0x15, None),
            ("#FFFFFF", 0xFF, 0xFF, 0xFF, None),
            ("ffffff", 0xFF, 0xFF, 0xFF, None),
            ("#aAbBcC", 0xAA, 0xBB, 0xCC, None),
            ("012345", 0x01, 0x23, 0x45, None),
            ("#6789aB", 0x67, 0x89, 0xAB, None),
            ("#15151580", 0x15, 0x15, 0x15, Some(0x80)),
            ("#06a49b99", 0x06, 0xA4, 0x9B, Some(0x99)),
            ("06a49b99", 0x06, 0xA4, 0x9B, Some(0x99)),
            ("#00ff0080", 0x00, 0xFF, 0x00, Some(0x80)),
            ("AaBbCcDd", 0xAA, 0xBB, 0xCC, Some(0xDD)),
            ("#00000000", 0x00, 0x00, 0x00, Some(0x00)),
            ("FFFFFFFF", 0xFF, 0xFF, 0xFF, Some(0xFF)),
        ];

        for &(input, r, g, b, a) in cases {
            let expected_alpha = a.map_or(1.0, |v| f64::from(v) / 255.0);
            assert_eq!(
                ColorBuilder::from_hex(String::from(input), Format::SRGB0_1),
                Ok(ColorBuilder {
                    red: f64::from(r) / 255.0,
                    green: f64::from(g) / 255.0,
                    blue: f64::from(b) / 255.0,
                    alpha: expected_alpha,
                }),
                "SRGB0_1 mismatch for {input:?}"
            );
            assert_eq!(
                ColorBuilder::from_hex(String::from(input), Format::SRGB0_255),
                Ok(ColorBuilder {
                    red: f64::from(r),
                    green: f64::from(g),
                    blue: f64::from(b),
                    alpha: expected_alpha,
                }),
                "SRGB0_255 mismatch for {input:?}"
            );
        }
    }

    #[test]
    fn test_from_hex_defaults_all_valid() {
        let colors = Colors::default();
        assert_eq!(
            colors.background.0,
            [
                15.0 / 255.0_f32,
                13.0 / 255.0_f32,
                14.0 / 255.0_f32,
                1.0_f32
            ]
        );
        assert_eq!(
            colors.hint_background,
            [
                0xF4 as f32 / 255.0,
                0xBF as f32 / 255.0,
                0x75 as f32 / 255.0,
                1.0_f32
            ]
        );
    }

    #[test]
    fn test_from_hex_invalid_size_table() {
        let cases = [
            "",
            "#",
            "abc",
            "#abc",
            "abcd",
            "#abcd",
            "12345",
            "#12345",
            "1234567",
            "#1234567",
            "123456789",
            "#123456789",
            "##112233",
            "12#345",
            "#12#345",
            "12#3456",
            "#112233#",
            "#112233#8",
        ];

        for input in cases {
            for fmt in [Format::SRGB0_1, Format::SRGB0_255] {
                assert_eq!(
                    ColorBuilder::from_hex(String::from(input), fmt),
                    Err(String::from("Error: Hex String size is not valid")),
                    "expected invalid size error for {input:?} ({fmt:?})"
                );
            }
        }
    }

    #[test]
    fn test_from_hex_invalid_character_table() {
        let cases = [
            "#invalid-color",
            "xyz",
            "z",
            "#12g",
            "#11223g",
            "#11223G",
            "# 112233",
            " #112233",
            "#112233 ",
            "#112 233",
            "#112233\n",
            "#112233\t",
            "12g",
            "g",
        ];

        for input in cases {
            for fmt in [Format::SRGB0_1, Format::SRGB0_255] {
                assert_eq!(
                    ColorBuilder::from_hex(String::from(input), fmt),
                    Err(String::from("Error: Character is not valid")),
                    "expected invalid character error for {input:?} ({fmt:?})"
                );
            }
        }
    }

    #[test]
    fn test_from_hex_non_ascii_digits_rejected() {
        // Non-ASCII Unicode \p{Nd} digits (Arabic-Indic and Devanagari) must be
        // rejected as invalid characters rather than passing a Unicode \d check
        // and panicking or failing during hex conversion.
        let cases = [
            "#\u{0660}\u{0660}\u{0661}\u{0661}\u{0662}\u{0662}",
            "#1122\u{0660}\u{0660}",
            "#11223\u{0966}",
            "#112233\u{0660}\u{0660}",
            "\u{0660}\u{0660}\u{0661}\u{0661}\u{0662}\u{0662}",
            "\u{0966}\u{0966}\u{0967}\u{0967}\u{0968}\u{0968}",
        ];

        for input in cases {
            for fmt in [Format::SRGB0_1, Format::SRGB0_255] {
                assert_eq!(
                    ColorBuilder::from_hex(String::from(input), fmt),
                    Err(String::from("Error: Character is not valid")),
                    "expected invalid character error for non-ASCII digit input {input:?} ({fmt:?})"
                );
            }
        }
    }

    #[test]
    fn test_from_hex_equivalence_exhaustive_and_fuzz() {
        // Reference predicate mirroring the two original regex definitions on ASCII:
        // 1. `(?i)[^#a-f\d]` -> any char outside `#`, `0..=9`, `a..=f`, `A..=F`
        //    returns `Err("Error: Character is not valid")` (checked first).
        // 2. `(?i)^#?[a-f\d]{6}([a-f\d]{2})?$` -> optional single leading `#`
        //    followed by 6 or 8 ASCII hex digits and end-of-string; otherwise
        //    returns `Err("Error: Hex String size is not valid")`.
        fn reference_from_hex(input: &str) -> Result<ColorBuilder, String> {
            let has_non_hex_char =
                input.chars().any(|c| c != '#' && !c.is_ascii_hexdigit());
            if has_non_hex_char {
                return Err(String::from("Error: Character is not valid"));
            }

            let body = input.strip_prefix('#').unwrap_or(input);
            let is_valid_hex_size = (body.len() == 6 || body.len() == 8)
                && body.chars().all(|c| c.is_ascii_hexdigit());
            if !is_valid_hex_size {
                return Err(String::from("Error: Hex String size is not valid"));
            }

            let r = u8::from_str_radix(&body[0..2], 16).unwrap();
            let g = u8::from_str_radix(&body[2..4], 16).unwrap();
            let b = u8::from_str_radix(&body[4..6], 16).unwrap();
            let alpha = if body.len() == 8 {
                f64::from(u8::from_str_radix(&body[6..8], 16).unwrap()) / 255.0
            } else {
                1.0
            };

            Ok(ColorBuilder {
                red: f64::from(r) / 255.0,
                green: f64::from(g) / 255.0,
                blue: f64::from(b) / 255.0,
                alpha,
            })
        }

        // Exhaustive enumeration of all strings of length 0..=3 over a small alphabet.
        let small_alphabet = ['#', '0', 'a', 'F', 'g', ' '];
        assert_eq!(
            ColorBuilder::from_hex(String::new(), Format::SRGB0_1),
            reference_from_hex("")
        );
        for &c0 in &small_alphabet {
            let s1: String = [c0].into_iter().collect();
            assert_eq!(
                ColorBuilder::from_hex(s1.clone(), Format::SRGB0_1),
                reference_from_hex(&s1),
                "mismatch for {s1:?}"
            );
            for &c1 in &small_alphabet {
                let s2: String = [c0, c1].into_iter().collect();
                assert_eq!(
                    ColorBuilder::from_hex(s2.clone(), Format::SRGB0_1),
                    reference_from_hex(&s2),
                    "mismatch for {s2:?}"
                );
                for &c2 in &small_alphabet {
                    let s3: String = [c0, c1, c2].into_iter().collect();
                    assert_eq!(
                        ColorBuilder::from_hex(s3.clone(), Format::SRGB0_1),
                        reference_from_hex(&s3),
                        "mismatch for {s3:?}"
                    );
                }
            }
        }

        // Deterministic fixed-seed LCG fuzzing of 5,000 strings of length 0..=10.
        let fuzz_alphabet = ['#', '0', '9', 'a', 'f', 'A', 'F', 'g', 'G', ' ', 'z'];
        let mut state: u64 = 0x5EED_1010_C010_0001;
        let mut next_u64 = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            state
        };

        for _ in 0..5_000 {
            let len = ((next_u64() >> 32) as usize) % 11;
            let mut s = String::with_capacity(len);
            for _ in 0..len {
                let idx = ((next_u64() >> 32) as usize) % fuzz_alphabet.len();
                s.push(fuzz_alphabet[idx]);
            }
            assert_eq!(
                ColorBuilder::from_hex(s.clone(), Format::SRGB0_1),
                reference_from_hex(&s),
                "fuzz mismatch for {s:?}"
            );
        }
    }
}
