//! The time a log line carries: the guest's local time, to the second, as the C# programs wrote it
//! (`DateTime.Now.ToString("s")`, as in 2026-12-11T20:42:56).

/// Now, in the guest's own time zone.
#[cfg(windows)]
pub fn now() -> String {
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: GetLocalTime only fills the struct it is given.
    let time = unsafe {
        let mut time = std::mem::zeroed();
        GetLocalTime(&mut time);
        time
    };
    format(
        time.wYear.into(),
        time.wMonth.into(),
        time.wDay.into(),
        time.wHour.into(),
        time.wMinute.into(),
        time.wSecond.into(),
    )
}

/// Now, in UTC: off Windows only the tests call it.
#[cfg(not(windows))]
pub fn now() -> String {
    let seconds =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs());
    let (year, month, day) = civil((seconds / 86_400) as i64);
    let in_day = seconds % 86_400;
    format(year, month, day, (in_day / 3600) as u32, (in_day / 60 % 60) as u32, (in_day % 60) as u32)
}

fn format(year: i64, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> String {
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}")
}

/// The date of a day counted from 1970-01-01 (Howard Hinnant's days-to-civil).
#[cfg(not(windows))]
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let of_era = z.rem_euclid(146_097);
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * of_year + 2) / 153;
    let day = (of_year - (153 * shifted + 2) / 5 + 1) as u32;
    let month = if shifted < 10 { shifted + 3 } else { shifted - 9 } as u32;
    (year_of_era + era * 400 + i64::from(month <= 2), month, day)
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn a_day_is_its_date() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(20_433), (2025, 12, 11));
        assert_eq!(civil(11_016), (2000, 2, 29));
    }

    #[test]
    fn now_reads_as_the_csharp_programs_wrote_it() {
        let now = now();
        assert_eq!(now.len(), 19, "{now}");
        assert_eq!(&now[10..11], "T");
    }
}
