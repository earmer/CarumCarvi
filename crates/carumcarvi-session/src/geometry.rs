use crate::error::{Error, ErrorKind, Result};

pub const MAX_DIMENSION: u32 = 16_384;
pub const MAX_PIXELS: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extent {
    pub width: u32,
    pub height: u32,
}

impl Extent {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        if width == 0
            || height == 0
            || width > MAX_DIMENSION
            || height > MAX_DIMENSION
            || u64::from(width) * u64::from(height) > MAX_PIXELS
        {
            return Err(Error::with_detail(
                ErrorKind::Protocol,
                "Unsupported framebuffer dimensions",
            ));
        }
        Ok(Self { width, height })
    }

    pub fn bytes(self) -> usize {
        self.width as usize * self.height as usize * 4
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn validate(self, extent: Extent) -> Result<()> {
        if self.width == 0
            || self.height == 0
            || self
                .x
                .checked_add(self.width)
                .is_none_or(|x| x > extent.width)
            || self
                .y
                .checked_add(self.height)
                .is_none_or(|y| y > extent.height)
        {
            return Err(Error::with_detail(
                ErrorKind::Protocol,
                "Rectangle exceeds the framebuffer",
            ));
        }
        Ok(())
    }
}

/// View scaling mode for the remote desktop inside the window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewMode {
    #[default]
    Fit,
    ActualSize,
    Stretch,
}

impl ViewMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Fit => "Fit",
            Self::ActualSize => "Actual Size",
            Self::Stretch => "Stretch",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Fit => Self::ActualSize,
            Self::ActualSize => Self::Stretch,
            Self::Stretch => Self::Fit,
        }
    }
}

/// Logical-coordinate rectangle describing where the remote image is drawn,
/// supporting aspect-ratio-preserving Fit and 1:1 Actual Size with panning.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub source: Extent,
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

impl Viewport {
    pub fn compute(
        source: Extent,
        container_w: f32,
        container_h: f32,
        scale_factor: f32,
        mode: ViewMode,
        pan: (f32, f32),
    ) -> Self {
        let cw = container_w.max(1.0);
        let ch = container_h.max(1.0);
        let dpr = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        let sw = source.width as f32;
        let sh = source.height as f32;

        let (draw_w, draw_h, left, top) = match mode {
            ViewMode::Fit => {
                let scale = (cw / sw).min(ch / sh);
                let w = (sw * scale).max(1.0);
                let h = (sh * scale).max(1.0);
                (w, h, (cw - w) * 0.5, (ch - h) * 0.5)
            }
            ViewMode::ActualSize => {
                let w = sw / dpr;
                let h = sh / dpr;
                let base_x = (cw - w) * 0.5;
                let base_y = (ch - h) * 0.5;
                let max_pan_x = ((w - cw) * 0.5).max(0.0);
                let max_pan_y = ((h - ch) * 0.5).max(0.0);
                let px = pan.0.clamp(-max_pan_x, max_pan_x);
                let py = pan.1.clamp(-max_pan_y, max_pan_y);
                (w, h, base_x + px, base_y + py)
            }
            ViewMode::Stretch => (cw, ch, 0.0, 0.0),
        };

        Self {
            source,
            left,
            top,
            width: draw_w,
            height: draw_h,
        }
    }

    /// Maps window-relative logical pointer coordinates to remote framebuffer pixels.
    /// Returns `None` when outside the image unless `dragging` is true.
    pub fn to_remote(self, x: f32, y: f32, dragging: bool) -> Option<(u16, u16)> {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        if !dragging
            && (x < self.left
                || y < self.top
                || x >= self.left + self.width
                || y >= self.top + self.height)
        {
            return None;
        }
        let nx = ((x - self.left) / self.width).clamp(0.0, 1.0);
        let ny = ((y - self.top) / self.height).clamp(0.0, 1.0);
        let rx = (nx * self.source.width as f32)
            .floor()
            .clamp(0.0, (self.source.width - 1) as f32) as u16;
        let ry = (ny * self.source.height as f32)
            .floor()
            .clamp(0.0, (self.source.height - 1) as f32) as u16;
        Some((rx, ry))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_preserves_aspect_and_ignores_margins() {
        let vp = Viewport::compute(
            Extent::new(1920, 1080).unwrap(),
            800.0,
            600.0,
            1.0,
            ViewMode::Fit,
            (0.0, 0.0),
        );
        assert!((vp.width - 800.0).abs() < 0.01);
        assert!((vp.height - 450.0).abs() < 0.01);
        assert!((vp.top - 75.0).abs() < 0.01);
        assert_eq!(vp.to_remote(400.0, 10.0, false), None);
        assert_eq!(vp.to_remote(400.0, 300.0, false), Some((960, 540)));
        assert_eq!(vp.to_remote(400.0, 10.0, true), Some((960, 0)));
    }

    #[test]
    fn actual_size_respects_dpr_and_clamps_pan() {
        let vp = Viewport::compute(
            Extent::new(2000, 1000).unwrap(),
            600.0,
            400.0,
            2.0,
            ViewMode::ActualSize,
            (500.0, -500.0),
        );
        assert_eq!(vp.width, 1000.0);
        assert_eq!(vp.height, 500.0);
        assert_eq!(vp.left, 0.0);
        assert_eq!(vp.top, -100.0);
    }
}
