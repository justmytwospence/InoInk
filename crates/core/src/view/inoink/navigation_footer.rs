//! Geometry shared by the InoInk navigation footers.

use crate::geom::Rectangle;
use crate::unit::scale_by_dpi;
use crate::view::SMALL_BAR_HEIGHT;

pub struct FooterSlots {
    pub back: Rectangle,
    pub center: Rectangle,
    pub previous: Option<Rectangle>,
    pub next: Option<Rectangle>,
}

impl FooterSlots {
    pub fn new(rect: Rectangle, paired: bool) -> Self {
        let height = i64::from(rect.height());
        let width = i64::from(rect.width());
        // Back gets two units and each arrow gets one. On a narrow row, apportion
        // the available width across those units rather than overlapping the cells.
        let units = if paired { 4 } else { 2 };
        let navigation_width = (units * height).min(width);
        let back_end = rect.min.x + (2 * navigation_width / units) as i32;
        let center_end = rect.max.x - (navigation_width - 2 * navigation_width / units) as i32;
        let next_start = rect.max.x - (navigation_width / units) as i32;
        let cell = |left, right| rect![left, rect.min.y, right, rect.max.y];
        Self {
            back: cell(rect.min.x, back_end),
            center: cell(back_end, center_end),
            previous: paired.then(|| cell(center_end, next_start)),
            next: paired.then(|| cell(next_start, rect.max.x)),
        }
    }
}

pub fn footer_rect(rect: Rectangle, dpi: u16) -> Rectangle {
    let height = (scale_by_dpi(SMALL_BAR_HEIGHT, dpi) as u32).min(rect.height()) as i32;
    rect![rect.min.x, rect.max.y - height, rect.max.x, rect.max.y]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_bands_and_slots_at_nonzero_origins() {
        for (width, height) in [(1264, 1680), (1680, 1264)] {
            let screen = rect![17, 31, 17 + width, 31 + height];
            let row = footer_rect(screen, 300);
            assert_eq!(row.height(), 121);
            assert_eq!(row.max, screen.max);
            for paired in [false, true] {
                let slots = FooterSlots::new(row, paired);
                assert_eq!(slots.back.width(), 242);
                assert_eq!(
                    slots.center.width(),
                    (width - if paired { 484 } else { 242 }) as u32
                );
                if paired {
                    let previous = slots.previous.unwrap();
                    let next = slots.next.unwrap();
                    assert_eq!(previous.min.x, slots.center.max.x);
                    assert_eq!(previous.max.x, next.min.x);
                    assert_eq!(previous.width(), 121);
                    assert_eq!(next.width(), 121);
                    assert_eq!(next.max, row.max);
                } else {
                    assert_eq!(slots.center.max, row.max);
                    assert!(slots.previous.is_none() && slots.next.is_none());
                }
                assert_eq!(slots.back.max.x, slots.center.min.x);
            }
        }
    }

    #[test]
    fn undersized_rows_are_bounded_partitions() {
        for width in 0..20 {
            let screen = rect![-23, 12, -23 + width, 24];
            let row = footer_rect(screen, 300);
            assert_eq!(row, screen);
            for paired in [false, true] {
                let slots = FooterSlots::new(row, paired);
                let mut x = row.min.x;
                for cell in [
                    Some(slots.back),
                    Some(slots.center),
                    slots.previous,
                    slots.next,
                ]
                .into_iter()
                .flatten()
                {
                    assert_eq!(cell.min.x, x);
                    assert!(cell.max.x >= x && row.contains(&cell));
                    assert_eq!(cell.height(), row.height());
                    x = cell.max.x;
                }
                assert_eq!(x, row.max.x);
            }
        }
    }
}
