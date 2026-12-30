use super::{COUNT, KIND, MARK, Place, delete_key, number};
use crate::broker::windows::rendezvous::Key;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, KEY_QUERY_VALUE, REG_OPTION_VOLATILE};

/// A key of this test's own, in the user's part of the registry.
fn place(name: &str) -> Place {
    let path = format!(r"Software\GuesthouseTest-{name}-{}", std::process::id());
    Place { root: HKEY_CURRENT_USER, path: path.leak() }
}

fn is_there(place: &Place) -> bool {
    Key::existing(place.root, place.path, KEY_QUERY_VALUE).is_ok()
}

#[test]
fn only_the_programs_that_are_named_get_a_dump() {
    let place = place("named");
    assert!(place.make(7).unwrap());
    place.add("game.exe").unwrap();
    let of_the_game = format!(r"{}\game.exe", place.path);
    let read = |path: &str, name| number(place.root, path, name);
    let said = [read(place.path, COUNT), read(&of_the_game, COUNT), read(&of_the_game, KIND)];
    place.clean();
    assert_eq!(said, [Some(0), Some(10), Some(1)]);
    assert!(!is_there(&place), "nothing is left");
}

#[test]
fn an_administrators_setting_stays_as_it_is() {
    let place = place("admin");
    let (key, _) = Key::open(place.root, place.path, None, REG_OPTION_VOLATILE, 0).unwrap();
    key.set_number(COUNT, 3).unwrap();
    let is_own = place.make(7).unwrap();
    let said = [COUNT, MARK].map(|name| number(place.root, place.path, name));
    drop(key);
    place.clean();
    let is_kept = is_there(&place);
    delete_key(place.root, place.path).unwrap();
    assert!(!is_own && is_kept);
    assert_eq!(said, [Some(3), None]);
}

#[test]
fn the_next_agent_takes_the_key_over_with_the_programs_in_it() {
    let place = place("next");
    assert!(place.make(7).unwrap());
    place.add("game.exe").unwrap();
    assert!(place.make(8).unwrap());
    let (mark, count) = (place.mark(), number(place.root, &format!(r"{}\game.exe", place.path), COUNT));
    place.clean();
    assert_eq!((mark, count), (Some(8), Some(10)));
}

#[test]
fn what_somebody_adds_meanwhile_stays() {
    let place = place("added");
    assert!(place.make(7).unwrap());
    place.add("game.exe").unwrap();
    let theirs = format!(r"{}\tool.exe", place.path);
    for path in [place.path, &theirs] {
        let (key, _) = Key::open(place.root, path, None, REG_OPTION_VOLATILE, 0).unwrap();
        key.set_number(KIND, 2).unwrap();
    }
    place.clean();
    let of_the_game = number(place.root, &format!(r"{}\game.exe", place.path), COUNT);
    let said = [(place.path, KIND), (&theirs, KIND), (place.path, COUNT), (place.path, MARK)];
    let said = said.map(|(path, name)| number(place.root, path, name));
    delete_key(place.root, &theirs).unwrap();
    delete_key(place.root, place.path).unwrap();
    assert_eq!(said, [Some(2), Some(2), None, None]);
    assert_eq!(of_the_game, None);
}

#[test]
fn a_setting_that_is_taken_away_meanwhile_is_not_made_again() {
    let place = place("gone");
    assert!(place.make(7).unwrap());
    place.clean();
    assert!(place.add("game.exe").is_err());
    assert!(!is_there(&place));
}
