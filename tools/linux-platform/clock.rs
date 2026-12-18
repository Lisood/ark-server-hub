//! What chrono's `Local` gives for a backup's name. Prints the offset of one fixed wall time.
use chrono::{Local, NaiveDate, TimeZone};

fn main() {
    let name = NaiveDate::from_ymd_opt(2026, 1, 15).unwrap().and_hms_opt(8, 0, 0).unwrap();
    println!("{}", Local.from_local_datetime(&name).earliest().unwrap().to_rfc3339());
}
