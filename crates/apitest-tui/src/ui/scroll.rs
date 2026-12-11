//! Scrolling a list that has a selection: the view stays where it is
//! while the selection moves inside it, and scrolls only when the
//! selection comes closer than a margin to its top or bottom, like vim's
//! `scrolloff`.

/// How many rows of context the selection keeps above and below it.
pub(super) const MARGIN: usize = 3;

/// The first shown row of a list of `len` rows in a pane `height` rows
/// tall, moved as little as possible from `offset` so that `selected`
/// keeps `margin` rows of context on both sides.
///
/// The margin is capped at half the pane, and shrinks at the ends of the
/// list so that the first and last rows are reachable. A list that fits
/// is not scrolled, and the result never scrolls past the last row, so a
/// list that shrank or a pane that grew moves the view back.
pub(super) fn follow(
    offset: usize,
    selected: usize,
    len: usize,
    height: usize,
    margin: usize,
) -> usize {
    if height == 0 || len <= height {
        return 0;
    }

    let selected = selected.min(len - 1);
    let margin = margin.min((height - 1) / 2);
    let lo = (selected + margin + 1).saturating_sub(height);
    let hi = selected.saturating_sub(margin);
    offset.clamp(lo, hi).min(len - height)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Moves the selection from `from` to `to` one row at a time in a list
    /// of 30 rows and a pane of 10, starting at `offset`; returns the
    /// offsets after each step.
    fn walk(offset: usize, from: usize, to: usize) -> Vec<usize> {
        let steps: Vec<usize> = if from <= to {
            (from + 1..=to).collect()
        } else {
            (to..from).rev().collect()
        };
        let mut at = offset;
        steps
            .into_iter()
            .map(|s| {
                at = follow(at, s, 30, 10, 3);
                at
            })
            .collect()
    }

    #[test]
    fn down_scrolls_at_the_margin_and_up_leaves_the_view() {
        // Down: still at 0 until row 6 needs three rows below it.
        let down = walk(0, 0, 29);
        assert_eq!(&down[..7], &[0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(down.last(), Some(&20));

        // Up from the bottom: the view stays until row 22 enters the margin.
        let up = walk(20, 29, 0);
        assert_eq!(&up[..7], &[20, 20, 20, 20, 20, 20, 19]);
        assert_eq!(up.last(), Some(&0));
    }

    #[test]
    fn jumps_keep_the_margin_or_reach_the_end() {
        // PageDown by 10 from the top, PageUp back.
        assert_eq!(follow(0, 10, 30, 10, 3), 4);
        assert_eq!(follow(4, 0, 30, 10, 3), 0);
        // End and Home.
        assert_eq!(follow(0, 29, 30, 10, 3), 20);
        assert_eq!(follow(20, 0, 30, 10, 3), 0);
        // A jump that lands inside the view does not scroll.
        assert_eq!(follow(10, 15, 30, 10, 3), 10);
    }

    #[test]
    fn a_list_that_fits_never_scrolls() {
        assert_eq!(follow(5, 4, 8, 10, 3), 0);
        assert_eq!(follow(5, 9, 10, 10, 3), 0);
        assert_eq!(follow(5, 0, 0, 10, 3), 0);
        assert_eq!(follow(5, 0, 5, 0, 3), 0);
    }

    #[test]
    fn a_shrunk_list_pulls_the_view_back() {
        // Scrolled to the bottom of 30, then folded to 15 with the
        // selection now past the end.
        assert_eq!(follow(20, 29, 15, 10, 3), 5);
        assert_eq!(follow(20, 3, 15, 10, 3), 0);
    }

    #[test]
    fn a_resize_keeps_the_selection_and_the_margin() {
        // Selection at 23 in a pane of 10 from 20, then the pane shrinks
        // to 4 (margin 1) and grows to 25.
        assert_eq!(follow(20, 23, 30, 4, 3), 21);
        assert_eq!(follow(21, 23, 30, 25, 3), 5);
        // A one-row pane has no margin and shows the selection.
        assert_eq!(follow(0, 12, 30, 1, 3), 12);
    }

    #[test]
    fn the_selection_is_always_shown_and_the_view_never_overshoots() {
        for len in 0..20 {
            for height in 0..10 {
                for offset in 0..25 {
                    for selected in 0..len {
                        let top = follow(offset, selected, len, height, MARGIN);
                        assert!(top <= len.saturating_sub(height));
                        if height > 0 {
                            assert!((top..top + height).contains(&selected));
                        }
                    }
                }
            }
        }
    }
}
