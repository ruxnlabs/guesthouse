use super::*;

#[test]
fn the_time_since_is_taken_in_32_bits() {
    assert_eq!(since(5000, 2000), 3000);
    assert_eq!(since(1000, u32::MAX - 999), 2000);
    assert_eq!(since(7, 7), 0);
}

/// Windows (or Wine) says when the last input was, and it is no later than now.
#[test]
fn windows_says_when_the_last_input_was() {
    let milliseconds = milliseconds().expect("GetLastInputInfo");
    assert!(milliseconds < u32::MAX / 2, "{milliseconds}");
}
