use std::path::Path;

const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n'];
const ICO_MAGIC: [u8; 4] = [0x00, 0x00, 0x01, 0x00];

/// Supported application icon image formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconFormat {
    /// Uncompressed SVG vector icon.
    Svg,
    /// PNG raster icon.
    Png,
    /// Windows ICO container.
    Ico,
}

impl IconFormat {
    /// Detects an icon format from a filename extension (case-insensitive).
    #[must_use]
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?;
        match ext.to_ascii_lowercase().as_str() {
            "svg" => Some(Self::Svg),
            "png" => Some(Self::Png),
            "ico" => Some(Self::Ico),
            _ => None,
        }
    }

    /// Detects an icon format from raw leading file bytes (useful for extensionless `.DirIcon`).
    #[must_use]
    pub fn sniff_from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(&PNG_MAGIC) {
            return Some(Self::Png);
        }
        if bytes.starts_with(&ICO_MAGIC) {
            return Some(Self::Ico);
        }

        let text = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
        if is_valid_svg(&text) {
            return Some(Self::Svg);
        }

        None
    }

    /// Returns the canonical lowercase file extension (without leading dot).
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Svg => "svg",
            Self::Png => "png",
            Self::Ico => "ico",
        }
    }

    /// Reports whether this format is resolution-independent vector artwork.
    #[must_use]
    pub const fn is_vector(self) -> bool {
        matches!(self, Self::Svg)
    }
}

/// Probed icon dimensions in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IconDimensions {
    /// Image width in pixels.
    pub width_px: u32,
    /// Image height in pixels.
    pub height_px: u32,
}

impl IconDimensions {
    /// Reports whether the image is square or nearly square (within 1.2x aspect ratio).
    #[must_use]
    pub fn is_near_square(self) -> bool {
        let min_side = self.min_side_px();
        let max_side = self.max_side_px();
        min_side > 0 && u64::from(max_side) * 10 <= u64::from(min_side) * 12
    }

    /// Returns the larger of `width_px` and `height_px`.
    #[must_use]
    pub const fn max_side_px(self) -> u32 {
        if self.width_px > self.height_px {
            self.width_px
        } else {
            self.height_px
        }
    }

    /// Returns the smaller of `width_px` and `height_px`.
    #[must_use]
    pub const fn min_side_px(self) -> u32 {
        if self.width_px < self.height_px {
            self.width_px
        } else {
            self.height_px
        }
    }
}

/// Probes PNG or ICO image dimensions from leading header bytes without full decoding.
#[must_use]
pub fn probe_raster_dimensions(bytes: &[u8]) -> Option<IconDimensions> {
    let size = imagesize::blob_size(bytes).ok()?;
    let width_px = u32::try_from(size.width).ok()?;
    let height_px = u32::try_from(size.height).ok()?;
    (width_px > 0 && height_px > 0).then_some(IconDimensions {
        width_px,
        height_px,
    })
}

/// Reports whether `text` looks like an SVG document containing an `<svg` root tag.
#[must_use]
pub fn is_valid_svg(text: &str) -> bool {
    text.to_ascii_lowercase().contains("<svg")
}

/// Formats a concise badge string for the icon picker tile (e.g., `SVG`, `512px`, `ICO`).
#[must_use]
pub fn format_icon_badge(format: IconFormat, dimensions: Option<IconDimensions>) -> String {
    if format.is_vector() {
        return "SVG".to_owned();
    }

    if let Some(dims) = dimensions {
        return format!("{}px", dims.max_side_px());
    }

    match format {
        IconFormat::Png => "PNG".to_owned(),
        IconFormat::Ico => "ICO".to_owned(),
        IconFormat::Svg => "SVG".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_png_and_ico_dimensions() {
        let mut png = Vec::new();
        png.extend_from_slice(&PNG_MAGIC);
        png.extend_from_slice(&13_u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&512_u32.to_be_bytes());
        png.extend_from_slice(&512_u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);

        let dims = probe_raster_dimensions(&png).expect("PNG IHDR should parse");
        assert_eq!(dims.width_px, 512);
        assert_eq!(dims.height_px, 512);
        assert!(dims.is_near_square());
        assert_eq!(format_icon_badge(IconFormat::Png, Some(dims)), "512px");

        let mut ico = Vec::new();
        ico.extend_from_slice(&ICO_MAGIC);
        ico.extend_from_slice(&2_u16.to_le_bytes());
        let mut entry_32 = [0_u8; 16];
        entry_32[0] = 32;
        entry_32[1] = 32;
        ico.extend_from_slice(&entry_32);
        ico.extend_from_slice(&[0_u8; 16]);

        assert_eq!(
            probe_raster_dimensions(&ico),
            Some(IconDimensions {
                width_px: 256,
                height_px: 256,
            })
        );
    }

    #[test]
    fn validates_and_sniffs_svg_with_multibyte_prefix() {
        assert!(is_valid_svg("<svg><circle/></svg>"));
        assert_eq!(format_icon_badge(IconFormat::Svg, None), "SVG");

        // Multi-byte UTF-8 comment splitting across the 4096-byte sniff boundary still sniffs SVG.
        let mut long_svg = String::from("<svg><!-- ");
        long_svg.push_str(&"é".repeat(2050));
        long_svg.push_str(" --></svg>");
        assert_eq!(
            IconFormat::sniff_from_bytes(long_svg.as_bytes()),
            Some(IconFormat::Svg)
        );
    }
}
