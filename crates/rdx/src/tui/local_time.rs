//! The day and time on this computer's own clock, for the automatic name of a computer that
//! paired with this one. Pairing tells a host nothing of what that computer is called, and the
//! name such a computer reports when it joins may never come (its sharing is off, or it is an
//! older build), so the moment it paired, as seen here, is what tells it from another until
//! then, and again if it withholds its name later.

use crate::pairing_names::TIME_OF_PAIRING;

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// A moment as the local clock shows it. `month` counts from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Moment {
    day: u32,
    month: u32,
    hour: u32,
    minute: u32,
}

/// `Viewer paired 1 Oct 14:02`. A moment no clock shows is left out, so the name is always
/// one the names file can hold: the pairing is then called `Viewer paired` alone.
fn worded(moment: Option<Moment>) -> String {
    let dated = moment.and_then(|moment| {
        let month = usize::try_from(moment.month.checked_sub(1)?).ok()?;
        let month = MONTHS.get(month)?;
        let is_on_a_clock =
            (1..=31).contains(&moment.day) && moment.hour < 24 && moment.minute < 60;
        let Moment {
            day, hour, minute, ..
        } = moment;
        is_on_a_clock.then(|| format!("{TIME_OF_PAIRING} {day} {month} {hour:02}:{minute:02}"))
    });
    dated.unwrap_or_else(|| TIME_OF_PAIRING.to_owned())
}

#[cfg(unix)]
fn now() -> Option<Moment> {
    let mut parts = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: `time` takes a null pointer and then only returns the time. `localtime_r` fills
    // the storage it is given and returns null when it could not, and then it is not read.
    let parts = unsafe {
        let seconds = libc::time(std::ptr::null_mut());
        if libc::localtime_r(&seconds, parts.as_mut_ptr()).is_null() {
            return None;
        }
        parts.assume_init()
    };
    Some(Moment {
        day: u32::try_from(parts.tm_mday).ok()?,
        month: u32::try_from(parts.tm_mon).ok()? + 1,
        hour: u32::try_from(parts.tm_hour).ok()?,
        minute: u32::try_from(parts.tm_min).ok()?,
    })
}

#[cfg(windows)]
fn now() -> Option<Moment> {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: a SYSTEMTIME is plain integers, for which all zeroes is a value, and
    // `GetLocalTime` only fills the one it is given.
    let time = unsafe {
        let mut time: SYSTEMTIME = std::mem::zeroed();
        GetLocalTime(&mut time);
        time
    };
    Some(Moment {
        day: time.wDay.into(),
        month: time.wMonth.into(),
        hour: time.wHour.into(),
        minute: time.wMinute.into(),
    })
}

/// The automatic name of a computer that paired with this one just now.
pub fn viewer_paired_now() -> String {
    worded(now())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pairing_names::{self, is_time_of_pairing};

    fn moment(day: u32, month: u32, hour: u32, minute: u32) -> Option<Moment> {
        Some(Moment {
            day,
            month,
            hour,
            minute,
        })
    }

    #[test]
    fn a_pairing_is_named_after_the_day_and_time_it_was_made() {
        assert_eq!(worded(moment(1, 10, 14, 2)), "Viewer paired 1 Oct 14:02");
        assert_eq!(worded(moment(31, 12, 0, 0)), "Viewer paired 31 Dec 00:00");
        for unreadable in [
            None,
            moment(0, 1, 0, 0),
            moment(1, 13, 0, 0),
            moment(1, 0, 0, 0),
        ] {
            assert_eq!(worded(unreadable), "Viewer paired");
        }
        assert_eq!(worded(moment(1, 1, 24, 0)), "Viewer paired");
        assert_eq!(worded(moment(1, 1, 0, 60)), "Viewer paired");
    }

    #[test]
    fn every_such_name_is_one_the_names_file_holds() {
        // One name the file cannot hold makes every saved name unreadable.
        let names = (1..=12).map(|month| worded(moment(31, month, 23, 59)));
        for name in names.chain([worded(None), viewer_paired_now()]) {
            assert_eq!(pairing_names::clean(&name).as_deref(), Ok(name.as_str()));
        }
    }

    #[test]
    fn the_time_of_a_pairing_is_told_from_what_a_computer_announces() {
        // The lists, the name cards and `rdx devices` treat these names apart, so every one
        // that is given has to be known again, with a readable clock and without.
        let given = [
            worded(moment(1, 10, 14, 2)),
            worded(None),
            viewer_paired_now(),
        ];
        for name in given {
            assert!(is_time_of_pairing(&name), "{name}");
        }
        for name in [
            "Synthetic studio",
            "Viewer",
            "Viewer paired1",
            "viewer paired",
            "",
        ] {
            assert!(!is_time_of_pairing(name), "{name}");
        }
    }
}
