//! Shared fixed-point coordinate primitives and partition enums used across
//! geometry, layout, pipeline, and interaction modules.

/// Subpixel resolution: `1 logical pixel = 64 subpixels`.
pub const SUBPX_PER_PX: u32 = 64;

/// Unsigned fixed-point subpixel magnitude for global positions and extents.
///
/// Always `>= 0` in global content space; convert to signed local viewport
/// coordinates only after subtracting the pane origin (ADR-0003).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SubPx(pub u64);

impl SubPx {
    pub const ZERO: Self = Self(0);

    /// Converts whole logical pixels into fixed-point subpixels.
    #[inline]
    #[must_use]
    pub const fn from_px(px: u32) -> Self {
        Self((px as u64) * (SUBPX_PER_PX as u64))
    }

    /// Converts whole `u64` logical pixels with overflow checking.
    #[inline]
    pub const fn checked_from_px_u64(px: u64) -> Option<Self> {
        match px.checked_mul(SUBPX_PER_PX as u64) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    /// Raw subpixel count.
    #[inline]
    pub const fn raw(self) -> u64 {
        self.0
    }

    /// Checked addition in subpixels.
    #[inline]
    pub const fn checked_add(self, rhs: Self) -> Option<Self> {
        match self.0.checked_add(rhs.0) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    /// Saturating subtraction in subpixels.
    #[inline]
    #[must_use]
    pub const fn saturating_sub(self, rhs: Self) -> Self {
        Self(self.0.saturating_sub(rhs.0))
    }

    /// Converts subpixels to `f64` logical pixels (for display/debugging only).
    #[inline]
    pub fn to_logical_f64(self) -> f64 {
        (self.0 as f64) / f64::from(SUBPX_PER_PX)
    }
}

/// Horizontal pin partition of a column or pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PinZone {
    Left,
    #[default]
    Center,
    Right,
}

/// Vertical partition of a viewport band.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum VerticalBand {
    Header,
    PinnedTop,
    #[default]
    Body,
    PinnedBottom,
}

/// Sort direction for a single sort key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SortDirection {
    #[default]
    Ascending,
    Descending,
}

impl SortDirection {
    /// Toggles ascending ↔ descending.
    #[inline]
    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::Ascending => Self::Descending,
            Self::Descending => Self::Ascending,
        }
    }
}

/// Snapped device-pixel half-open rectangle `[x0, x1) × [y0, y1)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PhysicalRect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl PhysicalRect {
    #[inline]
    pub const fn width(self) -> i32 {
        self.x1.saturating_sub(self.x0)
    }

    #[inline]
    pub const fn height(self) -> i32 {
        self.y1.saturating_sub(self.y0)
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.x1 <= self.x0 || self.y1 <= self.y0
    }

    #[inline]
    pub const fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }
}

/// Viewport-relative signed subpixel half-open rectangle `[x0, x1) × [y0, y1)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct LocalRect {
    pub x0: i64,
    pub y0: i64,
    pub x1: i64,
    pub y1: i64,
}

impl LocalRect {
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.x1 <= self.x0 || self.y1 <= self.y0
    }

    #[inline]
    pub const fn contains(self, x: i64, y: i64) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }
}

/// Bitmask controlling which edges of a selection rectangle should be stroked,
/// preventing double-border artifacts across pinned pane boundaries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct BorderEdges(pub u8);

impl BorderEdges {
    pub const NONE: Self = Self(0);
    pub const TOP: Self = Self(1 << 0);
    pub const RIGHT: Self = Self(1 << 1);
    pub const BOTTOM: Self = Self(1 << 2);
    pub const LEFT: Self = Self(1 << 3);
    pub const ALL: Self = Self(0b1111);

    #[inline]
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    #[must_use]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    #[inline]
    pub const fn contains(self, flag: Self) -> bool {
        (self.0 & flag.0) == flag.0
    }
}

/// Device scale factor encoded as Q16.16 fixed point (`1.0x = 65_536`, `1.5x = 98_304`).
///
/// Using fixed-point Q16.16 guarantees identical device-pixel snapping across x86,
/// ARM, and WebAssembly targets without platform float rounding drift.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScaleQ16(pub u32);

impl ScaleQ16 {
    pub const ONE: Self = Self(1 << 16);

    /// Converts a finite positive floating-point DPI scale factor into Q16.16.
    pub fn try_from_f32(scale: f32) -> Option<Self> {
        if !scale.is_finite() || scale <= 0.0 || scale > 64.0 {
            return None;
        }
        let raw = (f64::from(scale) * 65_536.0 + 0.5) as u32;
        (raw > 0).then_some(Self(raw))
    }

    /// Snaps a viewport-relative subpixel coordinate (in `1/64` logical px) to the
    /// nearest physical device pixel using exact `i128` round-half-away-from-zero.
    #[inline]
    pub const fn snap_subpx_to_device_px(self, local_subpx: i64) -> i32 {
        // value_px = local_subpx / 64 * (self.0 / 65536) = (local_subpx * self.0) / 2^22
        const SHIFT: u32 = 22;
        const HALF: i128 = 1i128 << (SHIFT - 1);
        let prod = (local_subpx as i128) * (self.0 as i128);
        let rounded = if prod >= 0 {
            (prod + HALF) >> SHIFT
        } else {
            -((-prod + HALF) >> SHIFT)
        };
        if rounded > i32::MAX as i128 {
            i32::MAX
        } else if rounded < i32::MIN as i128 {
            i32::MIN
        } else {
            rounded as i32
        }
    }
}

impl Default for ScaleQ16 {
    fn default() -> Self {
        Self::ONE
    }
}
/// Physical reading direction of the center pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LayoutDirection {
    #[default]
    Ltr,
    Rtl,
}

/// Physical side of a column's resize handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResizeEdge {
    Left,
    Right,
}
