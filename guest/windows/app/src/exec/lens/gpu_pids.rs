//! Which processes the graphics' events are captured of, as Windows only filters them for a few.

/// Keeps `alive` to the processes there are now, in the order in which they were first seen.
pub fn update_alive(alive: &mut Vec<u32>, now: &[u32]) {
    alive.retain(|pid| now.contains(pid));
    for &pid in now {
        if !alive.contains(&pid) {
            alive.push(pid);
        }
    }
}

/// Up to `most` of the live processes of all runs, in order of their numbers. Each run gets one after another,
/// so that no run takes all places, and its newest first, as what starts a program is there before it.
pub fn choose(runs: &[&[u32]], most: usize) -> Vec<u32> {
    let longest = runs.iter().map(|alive| alive.len()).max().unwrap_or(0);
    let by_turns =
        (0..longest).flat_map(|at| runs.iter().filter_map(move |alive| alive.iter().rev().nth(at)));
    let mut chosen = Vec::new();
    for &pid in by_turns {
        if chosen.len() == most {
            break;
        }
        if !chosen.contains(&pid) {
            chosen.push(pid);
        }
    }
    chosen.sort_unstable();
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_that_ended_makes_room_for_one_that_runs() {
        let mut alive = Vec::new();
        update_alive(&mut alive, &[10, 11, 12]);
        update_alive(&mut alive, &[12, 5000]);
        assert_eq!(alive, [12, 5000]);
        assert_eq!(choose(&[&alive], 8), [12, 5000]);
        assert_eq!(choose(&[&alive], 1), [5000]);
    }

    #[test]
    fn the_newest_count_first_whatever_their_numbers_are() {
        let mut alive = vec![900];
        for pid in 1..=9 {
            let now = [&alive[..], &[1000 - pid]].concat();
            update_alive(&mut alive, &now);
        }
        let chosen = choose(&[&alive], 8);
        assert_eq!(chosen, [991, 992, 993, 994, 995, 996, 997, 998]);
    }

    #[test]
    fn no_run_takes_the_places_of_another() {
        let (many, one): (Vec<u32>, Vec<u32>) = ((1..=20).collect(), vec![500]);
        for runs in [[&many[..], &one[..]], [&one[..], &many[..]]] {
            let chosen = choose(&runs, 8);
            assert_eq!(chosen.len(), 8);
            assert!(chosen.contains(&500) && chosen.contains(&20));
        }
        assert!(choose(&[], 8).is_empty() && choose(&[&[]], 8).is_empty());
    }
}
