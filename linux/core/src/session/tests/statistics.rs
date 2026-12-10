//! Statistics, which aren't kept: each query is refused, and each kind asked for is said once.

use super::*;
use std::collections::HashSet;

#[test]
fn asking_for_statistics_is_refused_each_time_and_each_kind_noted_once() {
    let mut session = session();
    for kind in [3, 3, 5, 40] {
        let mut asked = message(Command::QueryStatistics, HEADER_SIZE + 0x310);
        set_u32(&mut asked, HEADER_SIZE, kind);
        assert_eq!(status_of(&send(&mut session, &asked)), Status::NOT_SUPPORTED.0);
    }
    // A message too short to name a kind is refused like the rest.
    let reply = send(&mut session, &message(Command::QueryStatistics, HEADER_SIZE));
    assert_eq!(status_of(&reply), Status::NOT_SUPPORTED.0);
    let noted = HashSet::from([Some(3), Some(5), Some(40), None]);
    assert_eq!(session.statistics_refused, noted);
}
