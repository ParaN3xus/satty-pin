//! Pure geometry helpers for the pinned image window and its toolbar.
//!
//! Everything here works on logical pixels in niri's workspace view. The
//! rectangles may have negative origins so outputs placed left of or above
//! the primary one can be described. No IPC or GTK types are involved, so
//! the layout rules can be tested without a compositor.

/// Smallest logical edge length a pin window may shrink to.
pub const MIN_EDGE: i32 = 48;
/// Largest logical width a pin window may grow to.
pub const MAX_WIDTH: f64 = 8000.0;
/// Vertical distance between the pin and its toolbar.
pub const TOOLBAR_GAP: i32 = 6;
/// Space kept between a window and the edges of its output.
pub const OUTPUT_MARGIN: i32 = 4;
/// Fraction of the focused output a freshly opened pin may occupy.
const OUTPUT_FRACTION: f64 = 0.9;

/// An axis-aligned rectangle in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub const fn right(&self) -> i32 {
        self.x.saturating_add(self.width)
    }

    pub const fn bottom(&self) -> i32 {
        self.y.saturating_add(self.height)
    }

    /// Whether the point lies inside the rectangle. The right and bottom
    /// edges are exclusive so adjacent outputs never overlap.
    pub fn contains(&self, x: i32, y: i32) -> bool {
        self.width > 0
            && self.height > 0
            && x >= self.x
            && x < self.right()
            && y >= self.y
            && y < self.bottom()
    }

    /// Whether the centre of `rect` lies inside this rectangle.
    pub fn contains_center(&self, rect: Rect) -> bool {
        let center_x = f64::from(rect.x) + f64::from(rect.width) / 2.0;
        let center_y = f64::from(rect.y) + f64::from(rect.height) / 2.0;
        center_x >= f64::from(self.x)
            && center_x < f64::from(self.right())
            && center_y >= f64::from(self.y)
            && center_y < f64::from(self.bottom())
    }
}

/// The output whose rectangle contains the centre of `window`.
///
/// Floating windows belong to the output their centre is on, which is what
/// niri uses when it decides where a window is displayed.
pub fn output_containing(window: Rect, outputs: &[Rect]) -> Option<Rect> {
    outputs
        .iter()
        .copied()
        .find(|output| output.contains_center(window))
}

/// Aspect ratio of an image, falling back to square for empty images.
pub fn aspect(width: u32, height: u32) -> f64 {
    if width == 0 || height == 0 {
        1.0
    } else {
        f64::from(width) / f64::from(height)
    }
}

/// Initial window size for an image: its size in logical pixels, shrunk to
/// at most 90% of the focused output and never below [`MIN_EDGE`].
///
/// `scale` is the output scale factor that turns physical image pixels into
/// logical ones.
pub fn initial_size(
    image_width: u32,
    image_height: u32,
    output: Option<Rect>,
    scale: f64,
) -> (i32, i32) {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let mut width = (f64::from(image_width) / scale).max(1.0);
    let mut height = (f64::from(image_height) / scale).max(1.0);
    if let Some(output) = output {
        let limit_width = f64::from(output.width.max(1)) * OUTPUT_FRACTION;
        let limit_height = f64::from(output.height.max(1)) * OUTPUT_FRACTION;
        let shrink = (limit_width / width)
            .min(limit_height / height)
            .clamp(0.0, 1.0);
        width *= shrink;
        height *= shrink;
    }
    let grow = (f64::from(MIN_EDGE) / width)
        .max(f64::from(MIN_EDGE) / height)
        .max(1.0);
    (
        (width * grow).round() as i32,
        (height * grow).round() as i32,
    )
}

/// Clamps a requested width to a sane range and derives the height that
/// keeps `aspect`. At least one edge of the result stays at [`MIN_EDGE`].
pub fn clamp_size(width: f64, aspect: f64) -> (i32, i32) {
    let aspect = if aspect.is_finite() && aspect > 0.0 {
        aspect
    } else {
        1.0
    };
    // Keep the height at MIN_EDGE even for extreme aspect ratios; for those
    // the width has to exceed MAX_WIDTH, so widen the upper bound.
    let smallest = f64::from(MIN_EDGE) * aspect.max(1.0);
    let largest = MAX_WIDTH.max(smallest);
    let width = if width.is_finite() {
        width.clamp(smallest, largest)
    } else {
        smallest
    };
    let height = (width / aspect).max(1.0);
    // Extremely narrow images cannot satisfy both a minimum short edge and
    // a bounded long edge. Preserve the image ratio and prefer the bound.
    let shrink = (MAX_WIDTH / width).min(MAX_WIDTH / height).min(1.0);
    (
        (width * shrink).round().max(1.0) as i32,
        (height * shrink).round().max(1.0) as i32,
    )
}

/// Top-left position of the toolbar for a pin window.
///
/// The toolbar is centred under the pin with [`TOOLBAR_GAP`] between them.
/// When there is no room below, it flips above; either way it is kept inside
/// `output` with [`OUTPUT_MARGIN`]. Without a known output the natural,
/// unclamped position is returned.
pub fn toolbar_position(
    pin: Rect,
    bar_width: i32,
    bar_height: i32,
    output: Option<Rect>,
) -> (i32, i32) {
    let bar_width = bar_width.max(1);
    let bar_height = bar_height.max(1);
    let mut x = pin.x.saturating_add((pin.width - bar_width) / 2);
    let mut y = pin.y.saturating_add(pin.height).saturating_add(TOOLBAR_GAP);
    if let Some(output) = output {
        let left = output.x.saturating_add(OUTPUT_MARGIN);
        let top = output.y.saturating_add(OUTPUT_MARGIN);
        let right = output
            .right()
            .saturating_sub(bar_width)
            .saturating_sub(OUTPUT_MARGIN);
        let bottom = output
            .bottom()
            .saturating_sub(bar_height)
            .saturating_sub(OUTPUT_MARGIN);
        if y > bottom {
            y = pin.y.saturating_sub(bar_height).saturating_sub(TOOLBAR_GAP);
        }
        x = x.clamp(left, right.max(left));
        y = y.clamp(top, bottom.max(top));
    }
    (x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(left: f64, right: f64) -> bool {
        (left - right).abs() < 1e-9
    }

    #[test]
    fn initial_size_keeps_an_image_that_fits() {
        let output = Rect::new(0, 0, 1920, 1080);
        assert_eq!(initial_size(800, 600, Some(output), 1.0), (800, 600));
    }

    #[test]
    fn initial_size_shrinks_to_ninety_percent_of_the_output() {
        let output = Rect::new(0, 0, 1600, 1000);
        // Limits are 1440 x 900; the image is wider than tall, so the height
        // limit decides.
        assert_eq!(initial_size(4000, 3000, Some(output), 1.0), (1200, 900));
    }

    #[test]
    fn initial_size_uses_logical_pixels() {
        let output = Rect::new(0, 0, 1728, 1117);
        assert_eq!(initial_size(1600, 900, Some(output), 2.0), (800, 450));
    }

    #[test]
    fn initial_size_respects_the_minimum_edge() {
        let output = Rect::new(0, 0, 1920, 1080);
        assert_eq!(initial_size(10, 10, Some(output), 1.0), (48, 48));
    }

    #[test]
    fn initial_size_preserves_small_non_square_images() {
        assert_eq!(initial_size(100, 10, None, 1.0), (480, 48));
        assert_eq!(initial_size(10, 100, None, 1.0), (48, 480));
    }

    #[test]
    fn initial_size_without_an_output_uses_the_image_size() {
        assert_eq!(initial_size(800, 600, None, 1.0), (800, 600));
        // Invalid scale factors are treated as 1.
        assert_eq!(initial_size(800, 600, None, 0.0), (800, 600));
    }

    #[test]
    fn aspect_handles_empty_images() {
        assert!(approx(aspect(1600, 900), 16.0 / 9.0));
        assert!(approx(aspect(0, 900), 1.0));
        assert!(approx(aspect(1600, 0), 1.0));
    }

    #[test]
    fn clamp_size_keeps_the_aspect_ratio() {
        let (width, height) = clamp_size(100.0, 16.0 / 9.0);
        assert_eq!(width, 100);
        assert_eq!(height, 56);
        // Integer rounding may shift the ratio slightly.
        assert!((f64::from(width) / f64::from(height) - 16.0 / 9.0).abs() < 0.01);
    }

    #[test]
    fn clamp_size_enforces_minimum_and_maximum() {
        assert_eq!(clamp_size(10.0, 16.0 / 9.0), (85, 48));
        assert_eq!(clamp_size(100_000.0, 1.0), (8000, 8000));
        assert_eq!(clamp_size(40.0, 2.0), (96, 48));
    }

    #[test]
    fn extreme_portrait_and_landscape_sizes_are_bounded() {
        assert_eq!(clamp_size(8000.0, 0.01), (80, 8000));
        assert_eq!(clamp_size(800_000.0, 100.0), (8000, 80));
        assert_eq!(clamp_size(48.0, 0.001), (8, 8000));
    }

    #[test]
    fn clamp_size_handles_invalid_input() {
        assert_eq!(clamp_size(f64::NAN, 1.0), (48, 48));
        assert_eq!(clamp_size(100.0, 0.0), (100, 100));
        assert_eq!(clamp_size(100.0, f64::NAN), (100, 100));
    }

    #[test]
    fn toolbar_sits_below_and_centred() {
        let pin = Rect::new(100, 100, 800, 600);
        let output = Rect::new(0, 0, 1920, 1080);
        assert_eq!(toolbar_position(pin, 400, 40, Some(output)), (300, 706));
    }

    #[test]
    fn toolbar_flips_above_at_the_bottom_edge() {
        let pin = Rect::new(100, 860, 800, 180);
        let output = Rect::new(0, 0, 1920, 1080);
        // Below would start at 1046 and end at 1086, past the output.
        assert_eq!(toolbar_position(pin, 400, 40, Some(output)), (300, 814));
    }

    #[test]
    fn toolbar_clamps_horizontally() {
        let output = Rect::new(0, 0, 1920, 1080);
        let left = Rect::new(0, 100, 200, 200);
        assert_eq!(toolbar_position(left, 400, 40, Some(output)), (4, 306));
        let right = Rect::new(1700, 100, 200, 200);
        assert_eq!(toolbar_position(right, 400, 40, Some(output)), (1516, 306));
    }

    #[test]
    fn toolbar_handles_negative_output_coordinates() {
        let output = Rect::new(-1920, -100, 1920, 1080);
        let pin = Rect::new(-1800, -50, 600, 400);
        assert_eq!(toolbar_position(pin, 300, 40, Some(output)), (-1650, 356));
    }

    #[test]
    fn toolbar_without_an_output_is_not_clamped() {
        let pin = Rect::new(-1800, -50, 600, 400);
        assert_eq!(toolbar_position(pin, 300, 40, None), (-1650, 356));
    }

    #[test]
    fn output_containing_uses_the_window_centre() {
        let outputs = [Rect::new(0, 0, 1920, 1080), Rect::new(1920, 0, 1920, 1080)];
        // Centre at x = 2000 belongs to the right output.
        let right = Rect::new(1900, 100, 200, 100);
        assert_eq!(output_containing(right, &outputs), Some(outputs[1]));
        // Centre at x = 0 belongs to the left output.
        let left = Rect::new(-10, 100, 20, 100);
        assert_eq!(output_containing(left, &outputs), Some(outputs[0]));
        // Straddling windows go to the output holding the centre.
        let straddle = Rect::new(1800, 100, 300, 100);
        assert_eq!(output_containing(straddle, &outputs), Some(outputs[1]));
        // Outside every output.
        assert_eq!(
            output_containing(Rect::new(5000, 0, 100, 100), &outputs),
            None
        );
    }
}
