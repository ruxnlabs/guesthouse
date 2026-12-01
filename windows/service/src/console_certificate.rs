//! The certificate a machine's console needs on a Windows host. Before a machine's worker process
//! serves its console, Windows looks for a server certificate for this PC in the service store
//! `vmms\MY`, and serves nothing without one. Full Hyper-V's management service keeps one there; a
//! PC with only Virtual Machine Platform has none, and every console connection is dropped. So the
//! service makes sure, before each start, that a certificate that fits is there, and makes one when
//! none is.
//!
//! This is the deciding part: which certificates fit, and which of the service's own go. It works
//! on plain values, so it's tested anywhere. Reading the store and making the certificate are in
//! `windows::console_certificate`.

/// The friendly name the service gives its own certificates. Only certificates with it are ever
/// removed: one made by Hyper-V or anyone else is left alone.
pub const FRIENDLY_NAME: &str = "Guesthouse console";

/// How long a certificate the service makes is good for.
pub const YEARS: u16 = 10;

/// How close to its end a certificate stops counting as one that fits, so a new one is made in time.
pub const MARGIN_SECONDS: i64 = 30 * 24 * 60 * 60;

/// The enhanced key usage a TLS server's certificate needs: Server Authentication.
pub const SERVER_AUTHENTICATION: &str = "1.3.6.1.5.5.7.3.1";

/// Seconds between 1601, where Windows' file times start, and 1970, where Unix's do.
const FILETIME_TO_UNIX: i64 = 11_644_473_600;
/// A Windows file time counts in hundreds of nanoseconds.
const FILETIME_PER_SECOND: u64 = 10_000_000;

/// A certificate in the store, as much of it as the choice needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Its subject's common name.
    pub subject: String,
    /// The enhanced key usages it lists, as OIDs.
    pub usages: Vec<String>,
    /// When it starts and ends, in seconds since 1970.
    pub not_before: i64,
    pub not_after: i64,
    /// Whether it carries the service's friendly name.
    pub ours: bool,
    /// Whether its private key is there to be opened.
    pub has_key: bool,
}

/// What to do with the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// A certificate fits, so nothing changes.
    Keep,
    /// None fits: make one, then remove these of the service's own, by their place in the list.
    Make { remove: Vec<usize> },
}

/// Whether `found` is a certificate the console can be served with on the PC named `name` (its
/// fully qualified DNS name), at `now` in seconds since 1970.
pub fn fits(found: &Found, name: &str, now: i64) -> bool {
    !name.is_empty()
        && found.subject.to_lowercase() == name.to_lowercase()
        && found.usages.iter().any(|usage| usage == SERVER_AUTHENTICATION)
        && found.not_before <= now
        && now.saturating_add(MARGIN_SECONDS) < found.not_after
        && found.has_key
}

/// What to do with the store holding `found`, on the PC named `name`, at `now`. When any
/// certificate fits, whoever made it, nothing changes. Otherwise a new one is made, and every one of
/// the service's own goes, as none of them fits.
pub fn plan(found: &[Found], name: &str, now: i64) -> Plan {
    if found.iter().any(|certificate| fits(certificate, name, now)) {
        return Plan::Keep;
    }
    let remove =
        found.iter().enumerate().filter(|(_, certificate)| certificate.ours).map(|(at, _)| at).collect();
    Plan::Make { remove }
}

/// A Windows file time, as seconds since 1970.
pub fn unix_seconds(file_time: u64) -> i64 {
    (file_time / FILETIME_PER_SECOND) as i64 - FILETIME_TO_UNIX
}

/// The day `years` years after the given one. The 29th of February becomes the 28th when the year
/// it lands in has none.
pub fn years_later(year: u16, month: u16, day: u16, years: u16) -> (u16, u16, u16) {
    let year = year + years;
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    if month == 2 && day == 29 && !leap { (year, 2, 28) } else { (year, month, day) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAME: &str = "Desk.home.example";
    const NOW: i64 = 1_800_000_000;
    const YEAR: i64 = 365 * 24 * 60 * 60;

    fn good() -> Found {
        Found {
            subject: NAME.to_owned(),
            usages: vec![SERVER_AUTHENTICATION.to_owned()],
            not_before: NOW - YEAR,
            not_after: NOW + YEAR,
            ours: false,
            has_key: true,
        }
    }

    #[test]
    fn a_certificate_for_this_pc_with_server_authentication_and_its_key_fits() {
        assert!(fits(&good(), NAME, NOW));
        assert!(fits(&good(), "desk.HOME.example", NOW), "the name is compared without case");
    }

    #[test]
    fn one_for_another_name_or_no_name_does_not() {
        assert!(!fits(&good(), "other.home.example", NOW));
        assert!(!fits(&good(), "Desk", NOW));
        assert!(!fits(&Found { subject: String::new(), ..good() }, "", NOW));
    }

    #[test]
    fn one_without_server_authentication_does_not() {
        let client = "1.3.6.1.5.5.7.3.2".to_owned();
        assert!(!fits(&Found { usages: vec![client.clone()], ..good() }, NAME, NOW));
        assert!(!fits(&Found { usages: Vec::new(), ..good() }, NAME, NOW));
        assert!(fits(&Found { usages: vec![client, SERVER_AUTHENTICATION.to_owned()], ..good() }, NAME, NOW));
    }

    #[test]
    fn one_outside_its_dates_or_near_its_end_does_not() {
        assert!(!fits(&Found { not_before: NOW + 60, ..good() }, NAME, NOW), "not started");
        assert!(!fits(&Found { not_after: NOW - 60, ..good() }, NAME, NOW), "ended");
        assert!(!fits(&Found { not_after: NOW + MARGIN_SECONDS, ..good() }, NAME, NOW), "ends too soon");
        assert!(fits(&Found { not_after: NOW + MARGIN_SECONDS + 1, ..good() }, NAME, NOW));
    }

    #[test]
    fn one_without_its_key_does_not() {
        assert!(!fits(&Found { has_key: false, ..good() }, NAME, NOW));
    }

    #[test]
    fn when_one_fits_nothing_changes_even_with_old_ones_of_ours() {
        let old = Found { ours: true, not_after: NOW - 60, ..good() };
        assert_eq!(plan(&[old, good()], NAME, NOW), Plan::Keep);
        let ours = Found { ours: true, ..good() };
        assert_eq!(plan(&[ours], NAME, NOW), Plan::Keep);
    }

    #[test]
    fn an_empty_store_gets_a_new_one_and_nothing_goes() {
        assert_eq!(plan(&[], NAME, NOW), Plan::Make { remove: Vec::new() });
    }

    #[test]
    fn when_none_fits_ours_go_and_others_stay() {
        let renamed = Found { ours: true, subject: "old-name.home.example".into(), ..good() };
        let someone_elses = Found { not_after: NOW - 60, ..good() };
        let expired = Found { ours: true, not_after: NOW - 60, ..good() };
        assert_eq!(plan(&[renamed, someone_elses, expired], NAME, NOW), Plan::Make { remove: vec![0, 2] });
    }

    #[test]
    fn file_times_count_from_1601() {
        assert_eq!(unix_seconds(116_444_736_000_000_000), 0);
        assert_eq!(unix_seconds(116_444_736_000_000_000 + 15 * FILETIME_PER_SECOND + 9), 15);
    }

    #[test]
    fn ten_years_on_keeps_the_day_or_takes_the_28th_for_a_missing_29th() {
        assert_eq!(years_later(2026, 11, 30, 10), (2036, 11, 30));
        assert_eq!(years_later(2028, 2, 29, 10), (2038, 2, 28));
        assert_eq!(years_later(2028, 2, 29, 4), (2032, 2, 29));
        assert_eq!(years_later(2096, 2, 29, 4), (2100, 2, 28));
    }
}
