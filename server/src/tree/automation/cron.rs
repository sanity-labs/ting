//! Five numeric cron fields. Resolve each candidate wall time to its first
//! instant so missing minutes vanish and a fall-back never fires twice.
use super::*;
use chrono::{DateTime, Datelike, TimeZone, Timelike, Utc};
use chrono_tz::Tz;

pub(super) struct Cron {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    either_day: bool,
    pub zone: Tz,
}

fn field(text: &str, low: u32, high: u32) -> Result<u64> {
    let bad = || {
        invalid(format!(
            "Expected cron numbers {low}-{high}, ranges, lists or steps in {text}"
        ))
    };
    let num = |s: &str| {
        if !s.bytes().all(|c| c.is_ascii_digit()) {
            return Err(bad());
        }
        s.parse::<u32>().map_err(|_| bad())
    };
    let mut values = 0;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => (r, num(s)?),
            None => (part, 1),
        };
        let (a, b) = match range.split_once('-') {
            Some((a, b)) => (num(a)?, num(b)?),
            None if range == "*" => (low, high),
            None => {
                let a = num(range)?;
                (a, if part.contains('/') { high } else { a })
            }
        };
        if a < low || a > b || b > high || step == 0 || step > high + 1 - low {
            return Err(bad());
        }
        for value in (a..=b).step_by(step as usize) {
            values |= 1 << value;
        }
    }
    Ok(values)
}

pub(super) fn instant(ms: i64) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp_millis(ms).ok_or_else(|| invalid("Schedule time out of range"))
}
pub(super) fn utc(ms: i64) -> Result<String> {
    Ok(instant(ms)?.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

impl Cron {
    pub fn parse(text: &str, tz: &str) -> Result<Self> {
        let parts = text.split_whitespace().collect::<Vec<_>>();
        let [m, h, d, month, w] = parts.as_slice() else {
            return Err(invalid(
                "Expected five cron fields: minute hour day month weekday",
            ));
        };
        let weekdays = field(w, 0, 7)?;
        Ok(Self {
            minutes: field(m, 0, 59)?,
            hours: field(h, 0, 23)?,
            days: field(d, 1, 31)?,
            months: field(month, 1, 12)?,
            weekdays: weekdays | (weekdays >> 7),
            either_day: !d.starts_with('*') && !w.starts_with('*'),
            zone: tz
                .parse()
                .map_err(|_| invalid("Expected an IANA time zone such as Europe/Oslo"))?,
        })
    }

    pub fn local(&self, ms: i64) -> Result<String> {
        Ok(instant(ms)?.with_timezone(&self.zone).to_rfc3339())
    }

    pub fn next(&self, after: i64) -> Result<i64> {
        let start = instant(after)?.with_timezone(&self.zone);
        let mut date = start.date_naive();
        // A leap day can be eight years away on a century boundary.
        // Keep impossible dates (e.g. 31 February) bounded at installation.
        for _ in 0..(9 * 366) {
            let day = self.days & (1 << date.day()) != 0;
            let weekday = self.weekdays & (1 << date.weekday().num_days_from_sunday()) != 0;
            let selected = if self.either_day {
                day || weekday
            } else {
                day && weekday
            };
            if selected && self.months & (1 << date.month()) != 0 {
                let today = date == start.date_naive();
                let mut hours = self.hours;
                if today {
                    hours &= u64::MAX << start.hour()
                }
                while hours != 0 {
                    let h = hours.trailing_zeros();
                    hours &= hours - 1;
                    let mut minutes = self.minutes;
                    if today && h == start.hour() {
                        minutes &= u64::MAX << (start.minute() + 1)
                    }
                    while minutes != 0 {
                        let m = minutes.trailing_zeros();
                        minutes &= minutes - 1;
                        let wall = date.and_hms_opt(h, m, 0).unwrap();
                        if let Some(due) = self.zone.from_local_datetime(&wall).earliest()
                            && due.timestamp_millis() > after
                        {
                            return Ok(due.timestamp_millis());
                        }
                    }
                }
            }
            date = date
                .succ_opt()
                .ok_or_else(|| invalid("Schedule time out of range"))?;
        }
        Err(invalid("No matching cron time within nine years"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    pub fn at(s: &str) -> i64 {
        s.parse::<DateTime<Utc>>().unwrap().timestamp_millis()
    }
    #[test]
    fn numeric_cron_and_dst() {
        let oslo = Cron::parse("30 2 * * *", "Europe/Oslo").unwrap();
        for (from, to) in [
            ("2027-03-27T01:30:00Z", "2027-03-29T00:30:00Z"),
            ("2027-10-30T00:30:00Z", "2027-10-31T00:30:00Z"),
            ("2027-10-31T00:30:00Z", "2027-11-01T01:30:00Z"),
            ("2027-10-31T01:10:00Z", "2027-11-01T01:30:00Z"),
        ] {
            assert_eq!(oslo.next(at(from)).unwrap(), at(to));
        }
        let odd = Cron::parse("5,35 8-18/2 * */2 1-5", "UTC").unwrap();
        assert_eq!(
            odd.next(at("2027-01-01T18:35:00Z")).unwrap(),
            at("2027-01-04T08:05:00Z")
        );
        let leap = Cron::parse("0 0 29 2 *", "UTC").unwrap();
        assert_eq!(
            leap.next(at("2096-02-29T00:00:00Z")).unwrap(),
            at("2104-02-29T00:00:00Z")
        );
        for bad in [
            "* * * *",
            "60 * * * *",
            "*/0 * * * *",
            "* 3-1 * * *",
            "* * * * 9",
        ] {
            assert!(Cron::parse(bad, "UTC").is_err());
        }
        assert!(Cron::parse("0 0 31 2 *", "UTC").unwrap().next(0).is_err());
    }
}
