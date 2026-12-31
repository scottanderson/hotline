/// How far a box of text scrolls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Scroll {
    /// The rows scrolled past the top.
    pub top: u16,
    /// The width of the last draw, and the rows of each line at that width.
    line_rows: Option<(u16, Vec<usize>)>,
}

impl Scroll {
    /// [`Scroll::top`], and the rows of each line of the text at `width`.
    /// Calls `count` only when the width changes, as the text of a box never
    /// changes.
    pub(crate) fn at_width(
        &mut self,
        width: u16,
        count: impl FnOnce() -> Vec<usize>,
    ) -> (&mut u16, &[usize]) {
        self.line_rows.take_if(|(last, _)| *last != width);
        let (_, rows) = self.line_rows.get_or_insert_with(|| (width, count()));
        (&mut self.top, rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn at_width_counts_again_only_for_a_new_width() {
        let mut scroll = Scroll::default();
        assert_eq!(scroll.at_width(80, || vec![1, 2]).1, [1, 2]);
        assert_eq!(scroll.at_width(80, || vec![3]).1, [1, 2]);
        assert_eq!(scroll.at_width(40, || vec![3]).1, [3]);
    }
}
