// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Whether windows find room on the guest's one desktop. The helper places them (`place.rs` in
//! guest/windows/app), and this is its rule: a window goes to the first free corner beside those
//! before it, from the top and the left.

/// The pixels the helper leaves between two windows.
const GAP: i32 = 2;

pub(super) fn packs_into(sizes: &[(i32, i32)], w: i32, h: i32) -> bool {
    let mut placed: Vec<(i32, i32, i32, i32)> = Vec::new();
    for &(sw, sh) in sizes {
        let mut xs = vec![0];
        let mut ys = vec![0];
        for &(x, y, bw, bh) in &placed {
            xs.push(x + bw + GAP);
            ys.push(y + bh + GAP);
        }
        xs.sort_unstable();
        ys.sort_unstable();
        let free = |x: i32, y: i32| {
            placed.iter().all(|&(px, py, pw, ph)| {
                x >= px + pw + GAP || px >= x + sw + GAP || y >= py + ph + GAP || py >= y + sh + GAP
            })
        };
        let spot = ys
            .iter()
            .filter(|&&y| y + sh <= h)
            .flat_map(|&y| xs.iter().filter(|&&x| x + sw <= w).map(move |&x| (x, y)))
            .find(|&(x, y)| free(x, y));
        let Some((x, y)) = spot else { return false };
        placed.push((x, y, sw, sh));
    }
    true
}

/// The widest a resizable window may be so that all of them (width, height, resizable) find room,
/// above `least`. `Some(i32::MAX)` when they do as they are.
pub(super) fn widest(windows: &[(i32, i32, bool)], w: i32, h: i32, least: i32) -> Option<i32> {
    const STEPS: i32 = 32;
    let packs = |cap: i32| {
        let sizes: Vec<_> = windows.iter().map(|&(w, h, r)| (if r { w.min(cap) } else { w }, h)).collect();
        packs_into(&sizes, w, h)
    };
    if packs(i32::MAX) {
        return Some(i32::MAX);
    }
    let most = windows.iter().filter(|one| one.2).map(|one| one.0).max()?.min(w);
    (0..=STEPS).map(|step| most - (most - least) * step / STEPS).find(|&cap| cap >= least && packs(cap))
}

#[cfg(test)]
mod tests {
    use super::*;

    // The same cases as the helper's own test. The two have to agree.
    #[test]
    fn app_windows_pack_by_the_helpers_rule() {
        assert!(packs_into(&[(500, 400), (498, 400)], 1000, 400));
        assert!(!packs_into(&[(500, 400), (499, 400)], 1000, 400));
        assert!(packs_into(&[(600, 300), (600, 300)], 600, 602));
        assert!(!packs_into(&[(600, 300), (600, 300)], 600, 601));
        assert!(packs_into(&[], 0, 0));
    }

    #[test]
    fn app_windows_only_the_widest_give_way_and_no_more_than_needed() {
        let editor = (3900, 2600, true);
        let small = (1292, 1184, true);
        assert_eq!(widest(&[small, small, small, small], 5120, 2784, 640), Some(i32::MAX));
        // Two small windows lie one above the other beside the large one, which keeps the rest.
        let cap = widest(&[editor, small, small], 5120, 2784, 640).unwrap();
        assert!((3700..=3826).contains(&cap), "{cap}");
        assert_eq!(widest(&[(3900, 2600, false), (1300, 1184, false)], 5120, 2784, 640), None);
        assert_eq!(widest(&[editor, (4600, 1184, false)], 5120, 2784, 640), None);
    }
}
