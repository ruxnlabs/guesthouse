//! Pointer moves that came together, cut to the last of each run: the side putting them into a
//! guest catches up in one step when it has fallen behind, instead of replaying every place the
//! pointer passed. A press, a key or anything else between two moves keeps both, so a click still
//! lands where the pointer was when it was made.

use super::Packet;
use crate::input::Input;

/// `packets` with every move that another move follows straight after left out.
pub fn latest_moves(packets: Vec<Packet>) -> Vec<Packet> {
    let is_move = |packet: &Packet| matches!(packet, Packet::Input(Input::MoveTo { .. }));
    let mut kept: Vec<Packet> = Vec::with_capacity(packets.len());
    for packet in packets {
        if is_move(&packet)
            && let Some(last) = kept.last_mut()
            && is_move(last)
        {
            *last = packet;
        } else {
            kept.push(packet);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::BUTTON_LEFT;

    fn to(x: f64) -> Packet {
        Packet::Input(Input::MoveTo { x, y: 0.0 })
    }

    fn press(down: bool) -> Packet {
        Packet::Input(Input::Button { code: BUTTON_LEFT, down })
    }

    #[test]
    fn a_run_of_moves_is_its_last() {
        assert_eq!(latest_moves(vec![to(1.0), to(2.0), to(3.0)]), vec![to(3.0)]);
    }

    #[test]
    fn a_press_between_moves_keeps_the_place_it_was_made_at() {
        let drag = vec![to(1.0), to(2.0), press(true), to(3.0), to(4.0), press(false), to(5.0)];
        assert_eq!(latest_moves(drag), vec![to(2.0), press(true), to(4.0), press(false), to(5.0)]);
    }

    #[test]
    fn nothing_else_changes() {
        assert_eq!(latest_moves(vec![press(true), press(false)]), vec![press(true), press(false)]);
        assert_eq!(latest_moves(Vec::new()), Vec::<Packet>::new());
    }
}
