//! Pure transcript-scroll maths: where each block starts, and which prompt to jump to.
//!
//! A block occupies `heights[i]` rows followed by one separator row (see `draw_main`), so
//! block `i` starts at `sum(heights[..i]) + i`.

/// First row of block `i`.
pub fn block_start(heights: &[usize], i: usize) -> usize {
    heights.iter().take(i).sum::<usize>() + i.min(heights.len())
}

/// Target offset for "previous/next prompt" from the row currently at the top (`cur`).
/// `is_user[i]` marks user-prompt blocks. Previous = the last prompt starting above `cur`;
/// next = the first one starting below it. `None` when there is no such prompt (for "next"
/// the caller treats that as "go to the bottom").
pub fn prompt_jump(
    heights: &[usize],
    is_user: &[bool],
    cur: usize,
    forward: bool,
) -> Option<usize> {
    let mut starts = (0..heights.len().min(is_user.len()))
        .filter(|&i| is_user[i])
        .map(|i| block_start(heights, i));
    if forward {
        starts.find(|&s| s > cur)
    } else {
        starts.rfind(|&s| s < cur)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_start_counts_separator_rows() {
        let h = [3, 1, 4];
        assert_eq!(block_start(&h, 0), 0);
        assert_eq!(block_start(&h, 1), 4);
        assert_eq!(block_start(&h, 2), 6);
        assert_eq!(
            block_start(&h, 9),
            11,
            "past the end clamps the separator count"
        );
    }

    #[test]
    fn jumps_between_user_prompts() {
        // blocks: user(2) assistant(5) user(1) assistant(3)  → starts 0, 3, 9, 11
        let h = [2, 5, 1, 3];
        let u = [true, false, true, false];
        assert_eq!(prompt_jump(&h, &u, 12, false), Some(9));
        assert_eq!(
            prompt_jump(&h, &u, 9, false),
            Some(0),
            "strictly above the current row"
        );
        assert_eq!(prompt_jump(&h, &u, 0, false), None);
        assert_eq!(prompt_jump(&h, &u, 0, true), Some(9));
        assert_eq!(
            prompt_jump(&h, &u, 9, true),
            None,
            "no later prompt → caller goes to bottom"
        );
    }

    #[test]
    fn no_prompts_means_no_jump() {
        assert_eq!(prompt_jump(&[2, 2], &[false, false], 3, false), None);
        assert_eq!(prompt_jump(&[], &[], 0, true), None);
    }
}
