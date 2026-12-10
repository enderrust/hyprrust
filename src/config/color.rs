//! ARGB color values: parsing, display, and serde.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub(crate) const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }
}

impl fmt::Display for Color {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.a == 255 {
            write!(formatter, "#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
        } else {
            write!(
                formatter,
                "#{:02x}{:02x}{:02x}{:02x}",
                self.r, self.g, self.b, self.a
            )
        }
    }
}

impl FromStr for Color {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let value = raw.trim().trim_start_matches('#');

        if raw.trim().eq_ignore_ascii_case("transparent") {
            return Ok(Self::new(0, 0, 0, 0));
        }

        let digits = |index: usize| {
            let pair = value
                .get(index..index + 2)
                .ok_or_else(|| format!("invalid color {raw:?}"))?;
            u8::from_str_radix(pair, 16).map_err(|_| format!("invalid color {raw:?}"))
        };

        match value.len() {
            3 => {
                let expand = |index: usize| {
                    let digit = value.as_bytes()[index];
                    u8::from_str_radix(&format!("{}{}", digit as char, digit as char), 16)
                        .map_err(|_| format!("invalid color {raw:?}"))
                };
                Ok(Self::new(expand(0)?, expand(1)?, expand(2)?, 255))
            }
            6 => Ok(Self::new(digits(0)?, digits(2)?, digits(4)?, 255)),
            8 => Ok(Self::new(digits(0)?, digits(2)?, digits(4)?, digits(6)?)),
            _ => Err(format!(
                "invalid color {raw:?}: use #RGB, #RRGGBB, #RRGGBBAA, or transparent"
            )),
        }
    }
}

impl<'de> Deserialize<'de> for Color {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}
