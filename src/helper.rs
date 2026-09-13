
use std::time::SystemTime;

pub fn maybe_timeornow_to_timespec(t: Option<fuser::TimeOrNow>) -> nix::sys::time::TimeSpec {
    match t {
        Some(timeornow) => timeornow_to_timespec(timeornow),
        None => nix::sys::time::TimeSpec::UTIME_OMIT,
    }
}

pub fn timeornow_to_timespec(t: fuser::TimeOrNow) -> nix::sys::time::TimeSpec {
    match t {
        fuser::TimeOrNow::SpecificTime(timespec) => systemtime_to_timespec(timespec),
        fuser::TimeOrNow::Now => nix::sys::time::TimeSpec::UTIME_NOW,
    }
}

pub fn systemtime_to_timespec(t: SystemTime) -> nix::sys::time::TimeSpec {
    let duration = t.duration_since(SystemTime::UNIX_EPOCH)
        .expect("Time went backwards");
    nix::sys::time::TimeSpec::from_duration(duration)
}