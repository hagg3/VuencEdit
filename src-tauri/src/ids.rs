//! Boundary types for the byte-sized ids a webview can send (Stage 46.4, audit B-4 / B-8).
//!
//! A bad value fails *deserialisation*, with a clear error, before the command body runs: it
//! replaces the hand-written `if paint > 54` checks (and the places that forgot one) with a type.
//! Only the `#[tauri::command]` signatures take these; the `_inner`/`_ws` functions underneath keep
//! plain `u8`s, so tests and internal callers are unchanged (`.get()` at the one hand-off).

use serde::Deserialize;

/// A block id: `0..BLOCK_RGB.len()` (Eden's 0–127, including the 112–127 additions).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "u8")]
pub(crate) struct BlockId(u8);

impl BlockId {
    pub(crate) const COUNT: usize = voxel_core::colors::BLOCK_RGB.len();
    pub(crate) fn get(self) -> u8 { self.0 }
}

impl TryFrom<u8> for BlockId {
    type Error = String;
    fn try_from(v: u8) -> Result<Self, String> {
        if (v as usize) < Self::COUNT { Ok(BlockId(v)) } else {
            Err(format!("Invalid block type {v}: must be 0–{}", Self::COUNT - 1))
        }
    }
}

/// A paint id: `0..=54` (`PAINT_RGB`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "u8")]
pub(crate) struct PaintId(u8);

impl PaintId {
    pub(crate) const MAX: u8 = (voxel_core::colors::PAINT_RGB.len() - 1) as u8;
    pub(crate) fn get(self) -> u8 { self.0 }
}

impl TryFrom<u8> for PaintId {
    type Error = String;
    fn try_from(v: u8) -> Result<Self, String> {
        if v <= Self::MAX { Ok(PaintId(v)) } else {
            Err(format!("Invalid paint byte {v}: must be 0–{}", Self::MAX))
        }
    }
}

/// The sculpt modes the UI sends. Parsed once at the boundary, so an unknown mode is an error rather
/// than the old silent `_ => {}` no-op, and no string slicing happens on a webview-supplied label.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum SculptMode {
    Smooth, Raise, Lower, Noise, Flatten, Thermal, Grab, Hydro, Stamp, Terrace, Sharpen, Slope, Smear, Rock, Carve,
}

impl SculptMode {
    /// Every mode, in the UI's order.
    pub(crate) const ALL: [SculptMode; 15] = [
        Self::Smooth, Self::Raise, Self::Lower, Self::Noise, Self::Flatten, Self::Thermal, Self::Grab, Self::Hydro,
        Self::Stamp, Self::Terrace, Self::Sharpen, Self::Slope, Self::Smear, Self::Rock, Self::Carve,
    ];

    /// The wire string.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Smooth => "smooth", Self::Raise => "raise", Self::Lower => "lower", Self::Noise => "noise",
            Self::Flatten => "flatten", Self::Thermal => "thermal", Self::Grab => "grab", Self::Hydro => "hydro",
            Self::Stamp => "stamp", Self::Terrace => "terrace", Self::Sharpen => "sharpen", Self::Slope => "slope",
            Self::Smear => "smear", Self::Rock => "rock", Self::Carve => "carve",
        }
    }

    /// The name for undo labels: `"Raise"`, `"Rock"`, …
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Smooth => "Smooth", Self::Raise => "Raise", Self::Lower => "Lower", Self::Noise => "Noise",
            Self::Flatten => "Flatten", Self::Thermal => "Thermal", Self::Grab => "Grab", Self::Hydro => "Hydro",
            Self::Stamp => "Stamp", Self::Terrace => "Terrace", Self::Sharpen => "Sharpen", Self::Slope => "Slope",
            Self::Smear => "Smear", Self::Rock => "Rock", Self::Carve => "Carve",
        }
    }

    /// Rock and Carve write a volumetric field around a centre instead of blending column heights:
    /// they reach `rock_stamp_pad` past the footprint and bypass the heightmap, the weight and the
    /// float workspace.
    pub(crate) fn is_field(self) -> bool { matches!(self, Self::Rock | Self::Carve) }
}

/// The wire string → mode (`"raise"`, not `"Raise"`), the same set serde accepts. For callers that hold
/// a string rather than a deserialised request (the `#[cfg(test)]` entry points).
impl std::str::FromStr for SculptMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        Self::ALL.into_iter().find(|m| m.as_str() == s).ok_or_else(|| format!("Unknown sculpt mode {s:?}"))
    }
}

/// Test fixtures spell modes as `"raise".into()`; an unknown one is a typo in the test, so it panics.
#[cfg(test)]
impl From<&str> for SculptMode {
    fn from(s: &str) -> Self { s.parse().expect("a known sculpt mode") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse<T: for<'a> Deserialize<'a>>(json: &str) -> Result<T, String> {
        serde_json::from_str(json).map_err(|e| e.to_string())
    }

    #[test]
    fn block_and_paint_ids_reject_out_of_range_at_deserialisation() {
        assert_eq!(parse::<BlockId>("127").unwrap().get(), 127);
        assert!(parse::<BlockId>("128").unwrap_err().contains("Invalid block type 128"));
        assert_eq!(parse::<PaintId>("54").unwrap().get(), 54);
        assert!(parse::<PaintId>("55").unwrap_err().contains("Invalid paint byte 55"));
        // Inside the `Option`s the commands use, and a JS `null`.
        assert!(parse::<Option<BlockId>>("200").is_err());
        assert_eq!(parse::<Option<PaintId>>("null").unwrap(), None);
        assert_eq!(BlockId::COUNT, 128);
    }

    #[test]
    fn sculpt_mode_round_trips_and_rejects_unknowns() {
        for m in ["smooth", "raise", "lower", "noise", "flatten", "thermal", "grab", "hydro", "stamp",
                  "terrace", "sharpen", "slope", "smear", "rock", "carve"] {
            assert_eq!(parse::<SculptMode>(&format!("\"{m}\"")).unwrap().as_str(), m);
            assert_eq!(m.parse::<SculptMode>().unwrap().as_str(), m);
        }
        // `label` is the wire string with its first letter upper-cased, for every mode.
        for m in SculptMode::ALL {
            let w = m.as_str();
            assert_eq!(m.label(), w[..1].to_uppercase() + &w[1..]);
        }
        assert!("Raise".parse::<SculptMode>().is_err() && "".parse::<SculptMode>().is_err());
        // The old `&mode[1..]` panicked on a multi-byte first char before the mode was checked.
        for bad in ["\"éclair\"", "\"\"", "\"Raise\"", "\"nope\""] {
            assert!(parse::<SculptMode>(bad).is_err(), "{bad}");
        }
    }
}
