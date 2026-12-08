//! Calendar functions: `CRON_NEXT` and `CRON_MATCHES` (cron expressions)
//! and `HOLIDAYS` (the public holidays of a country).
//!
//! Dates are read as everywhere else (a timestamp in milliseconds or an ISO
//! string) and times of day are those of the `timezone` argument, UTC when
//! it is absent.

use crate::error::{DbError, DbResult};
use crate::sdbql::executor::utils::parse_datetime;
use chrono::{
    DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, Offset, TimeZone, Timelike, Utc,
};
use chrono_tz::Tz;
use serde_json::{json, Value};

pub fn evaluate(name: &str, args: &[Value]) -> DbResult<Option<Value>> {
    Ok(Some(match name {
        "CRON_NEXT" | "CRON_MATCHES" => cron(name, args)?,
        "HOLIDAYS" => holidays(args)?,
        _ => return Ok(None),
    }))
}

fn err(text: String) -> DbError {
    DbError::ExecutionError(text)
}

// ---------------------------------------------------------------------------
// Cron
// ---------------------------------------------------------------------------

/// Longest cron expression read.
const MAX_CRON_CHARS: usize = 256;
/// How far ahead CRON_NEXT looks: `0 0 29 2 *` waits 8 years at most.
const CRON_HORIZON_YEARS: i32 = 12;
/// The last year CRON_NEXT answers in.
const MAX_CRON_YEAR: i32 = 9_999;

const MONTH_NAMES: [&str; 12] = [
    "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
];
const DAY_NAMES: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];

/// A cron expression: for each field, the set of its values as bits.
struct Cron {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    /// Sunday is 0.
    weekdays: u64,
    /// The day of the month, or the day of the week, is `*`: the other one
    /// decides. When both are given a day matching either is taken, as cron
    /// does.
    any_day: bool,
    any_weekday: bool,
}

/// One value of a field: a number from `min` to `max`, or one of `names`
/// (the first of which is `min`).
fn cron_value(text: &str, what: &str, min: u32, max: u32, names: &[&str]) -> Result<u32, String> {
    if let Some(at) = names.iter().position(|n| n.eq_ignore_ascii_case(text)) {
        return Ok(min + at as u32);
    }
    let article = if what.starts_with('h') { "an" } else { "a" };
    text.parse()
        .ok()
        .filter(|v| (min..=max).contains(v))
        .ok_or_else(|| format!("'{text}' is not {article} {what} ({min} to {max})"))
}

/// The values of one field: a list of `*`, `a`, `a-b`, each with an
/// optional `/step`.
fn cron_field(text: &str, what: &str, min: u32, max: u32, names: &[&str]) -> Result<u64, String> {
    let mut set = 0;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => {
                let step: u32 =
                    step.parse().ok().filter(|s| *s >= 1).ok_or_else(|| {
                        format!("in '{part}' the step after / is a number from 1")
                    })?;
                (range, Some(step))
            }
            None => (part, None),
        };
        let value = |text| cron_value(text, what, min, max, names);
        let (low, high) = if range == "*" {
            (min, max)
        } else if let Some((low, high)) = range.split_once('-') {
            match (value(low)?, value(high)?) {
                // `SAT-SUN`, `5-0`: a week that ends on Sunday, which is
                // 7 as well as 0.
                (low, 0) if max == 7 && low > 0 => (low, 7),
                bounds => bounds,
            }
        } else {
            // `5/15` is `5-59/15`.
            let low = value(range)?;
            (low, if step.is_some() { max } else { low })
        };
        if low > high {
            return Err(format!("the {what} range '{range}' runs backwards"));
        }
        let mut v = low;
        while v <= high {
            set |= 1 << v;
            v += step.unwrap_or(1);
        }
    }
    Ok(set)
}

/// Whether `value` is in the set.
fn has(set: u64, value: u32) -> bool {
    (set >> value) & 1 == 1
}

impl Cron {
    /// `minute hour day-of-month month day-of-week`, or `@daily` and its
    /// kin.
    fn parse(expr: &str) -> Result<Self, String> {
        if expr.len() > MAX_CRON_CHARS {
            return Err(format!(
                "the expression is longer than {MAX_CRON_CHARS} characters"
            ));
        }
        let expr = match expr.trim().to_ascii_lowercase().as_str() {
            "@yearly" | "@annually" => "0 0 1 1 *".to_string(),
            "@monthly" => "0 0 1 * *".to_string(),
            "@weekly" => "0 0 * * 0".to_string(),
            "@daily" | "@midnight" => "0 0 * * *".to_string(),
            "@hourly" => "0 * * * *".to_string(),
            other if other.starts_with('@') => {
                return Err(format!(
                    "unknown shorthand '{other}' (known: @yearly, @annually, @monthly, @weekly, \
                     @daily, @midnight, @hourly)"
                ))
            }
            _ => expr.trim().to_string(),
        };
        let fields: Vec<&str> = expr.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields[..] else {
            return Err(format!(
                "a cron expression has 5 fields (minute hour day-of-month month day-of-week), \
                 not {}",
                fields.len()
            ));
        };
        // `?` is how some schedulers write the `*` of a day field.
        let day = if day == "?" { "*" } else { day };
        let weekday = if weekday == "?" { "*" } else { weekday };
        let weekdays = cron_field(weekday, "day of the week", 0, 7, &DAY_NAMES)?;
        Ok(Self {
            minutes: cron_field(minute, "minute", 0, 59, &[])?,
            hours: cron_field(hour, "hour", 0, 23, &[])?,
            days: cron_field(day, "day of the month", 1, 31, &[])?,
            months: cron_field(month, "month", 1, 12, &MONTH_NAMES)?,
            // 7 is Sunday too.
            weekdays: (weekdays | weekdays >> 7) & 0x7f,
            any_day: day.starts_with('*'),
            any_weekday: weekday.starts_with('*'),
        })
    }

    fn day_matches(&self, date: NaiveDate) -> bool {
        let day = has(self.days, date.day());
        let weekday = has(self.weekdays, date.weekday().num_days_from_sunday());
        if self.any_day || self.any_weekday {
            day && weekday
        } else {
            day || weekday
        }
    }

    /// Whether the minute `at` falls in is one of the expression's.
    fn matches(&self, at: NaiveDateTime) -> bool {
        has(self.months, at.month())
            && self.day_matches(at.date())
            && has(self.hours, at.hour())
            && has(self.minutes, at.minute())
    }

    /// The first minute from `at` on, read as a date and time with no
    /// timezone, that the expression takes; `None` past `last_year`.
    fn next_on_a_fixed_clock(
        &self,
        mut at: NaiveDateTime,
        last_year: i32,
    ) -> Option<NaiveDateTime> {
        let midnight = |date: NaiveDate| date.and_hms_opt(0, 0, 0);
        while at.year() <= last_year {
            if !has(self.months, at.month()) {
                let (year, month) = match at.month() {
                    12 => (at.year() + 1, 1),
                    month => (at.year(), month + 1),
                };
                at = midnight(NaiveDate::from_ymd_opt(year, month, 1)?)?;
            } else if !self.day_matches(at.date()) {
                at = midnight(at.date().succ_opt()?)?;
            } else if !has(self.hours, at.hour()) {
                at = at.date().and_hms_opt(at.hour(), 0, 0)? + Duration::hours(1);
            } else if !has(self.minutes, at.minute()) {
                at += Duration::minutes(1);
            } else {
                return Some(at);
            }
        }
        None
    }

    /// The first minute after `after` that the expression takes on the
    /// clock of `tz`: the first one `matches` says yes to. `None` when
    /// there is none in the years ahead (`0 0 31 2 *`).
    ///
    /// So when clocks go forward, a time that does not exist that day is
    /// skipped; when they go back, a time that comes twice is taken twice,
    /// and a job of every hour keeps running every hour.
    fn next(&self, after: DateTime<Utc>, tz: Tz) -> Option<DateTime<Utc>> {
        let minute = Duration::minutes(1);
        let start = after.naive_utc();
        // Past the calendar there is nothing to look for.
        if start.year() > MAX_CRON_YEAR {
            return None;
        }
        let last_year = (start.year() + CRON_HORIZON_YEARS).min(MAX_CRON_YEAR);
        let mut cursor = start.date().and_hms_opt(start.hour(), start.minute(), 0)? + minute;
        // One turn per stretch of time with the same offset from UTC: on
        // it the clock runs straight, and the search is one over dates.
        for _ in 0..MAX_CRON_OFFSET_CHANGES {
            let offset = offset_at(tz, cursor);
            let found = self.next_on_a_fixed_clock(cursor + offset.whole_minutes(), last_year)?
                - offset.whole_minutes();
            match offset.first_change(tz, cursor, found) {
                // The clock changed before `found`: look again from there.
                Some(change) => cursor = change,
                None if found.year() > MAX_CRON_YEAR => return None,
                None => return Some(Utc.from_utc_datetime(&found)),
            }
        }
        None
    }
}

/// Most changes of a timezone's offset CRON_NEXT walks through: two a year
/// over the years it looks ahead, with room to spare.
const MAX_CRON_OFFSET_CHANGES: usize = 256;

/// What a timezone's clock adds to UTC, in seconds, at one instant.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ClockOffset(i32);

fn offset_at(tz: Tz, utc: NaiveDateTime) -> ClockOffset {
    ClockOffset(tz.offset_from_utc_datetime(&utc).fix().local_minus_utc())
}

impl ClockOffset {
    /// The offset as whole minutes: a UTC minute falls in the local minute
    /// that many minutes away, whatever seconds an old offset carries.
    fn whole_minutes(self) -> Duration {
        Duration::minutes(i64::from(self.0.div_euclid(60)))
    }

    /// The first minute after `from`, up to `until`, at which `tz` no
    /// longer has this offset.
    fn first_change(
        self,
        tz: Tz,
        from: NaiveDateTime,
        until: NaiveDateTime,
    ) -> Option<NaiveDateTime> {
        if tz == chrono_tz::UTC {
            return None;
        }
        // A day at a time (no clock changes twice in a day), then by
        // halves inside the day of the change.
        let mut same = from;
        while same < until {
            let ahead = (same + Duration::days(1)).min(until);
            if offset_at(tz, ahead) == self {
                same = ahead;
                continue;
            }
            let (mut same, mut changed) = (same, ahead);
            while changed - same > Duration::minutes(1) {
                let middle = same + Duration::minutes((changed - same).num_minutes() / 2);
                if offset_at(tz, middle) == self {
                    same = middle;
                } else {
                    changed = middle;
                }
            }
            return Some(changed);
        }
        None
    }
}

fn timezone(name: &str, v: Option<&Value>) -> DbResult<Tz> {
    match v {
        None | Some(Value::Null) => Ok(chrono_tz::UTC),
        Some(Value::String(s)) => s
            .parse()
            .map_err(|_| err(format!("unknown timezone '{s}'"))),
        Some(_) => Err(err(format!("{name}: timezone must be a string"))),
    }
}

/// `CRON_NEXT(expression, [from], [timezone])`: when the cron expression
/// next fires after `from`, as an ISO date; null when it never does.
/// `CRON_MATCHES(expression, [date], [timezone])`: whether it fires in the
/// minute of `date`. The date left out is now; a null one gives null, as a
/// date does in the other date functions, so that a document without the
/// field is not taken for the present.
///
/// The expression is the five fields of crontab — minute, hour, day of the
/// month, month, day of the week (0 or 7 is Sunday) — each `*`, a value, a
/// range `a-b`, a list `a,b`, with a step `*/n`; months and days by name
/// too (`MON-FRI`), and `@hourly`, `@daily`, `@weekly`, `@monthly`,
/// `@yearly`. As in cron, when both days are given a day matching either
/// is taken.
fn cron(name: &str, args: &[Value]) -> DbResult<Value> {
    if args.is_empty() || args.len() > 3 {
        return Err(err(format!(
            "{name} requires 1-3 arguments: expression, [{}], [timezone]",
            if name == "CRON_NEXT" { "from" } else { "date" }
        )));
    }
    let expr = match &args[0] {
        Value::Null => return Ok(Value::Null),
        Value::String(expr) => expr,
        _ => {
            return Err(err(format!(
                "{name}: the expression is text, like \"0 9 * * MON-FRI\""
            )))
        }
    };
    let cron = Cron::parse(expr).map_err(|why| err(format!("{name}: {why}")))?;
    let at = match args.get(1) {
        None => Utc::now(),
        Some(Value::Null) => return Ok(Value::Null),
        Some(date) => parse_datetime(date)?,
    };
    let tz = timezone(name, args.get(2))?;
    Ok(if name == "CRON_NEXT" {
        match cron.next(at, tz) {
            Some(next) => Value::String(next.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
            None => Value::Null,
        }
    } else {
        Value::Bool(cron.matches(at.with_timezone(&tz).naive_local()))
    })
}

// ---------------------------------------------------------------------------
// HOLIDAYS
// ---------------------------------------------------------------------------

/// Years HOLIDAYS answers for: the Gregorian calendar's.
const HOLIDAY_YEARS: std::ops::RangeInclusive<i64> = 1583..=9999;
/// Most years asked for at once.
const MAX_HOLIDAY_YEARS: usize = 200;

/// Easter Sunday of a Gregorian year (Meeus, Jones and Butcher).
fn easter(year: i32) -> Option<NaiveDate> {
    let a = year % 19;
    let b = year / 100;
    let c = year % 100;
    let d = b / 4;
    let e = b % 4;
    let f = (b + 8) / 25;
    let g = (b - f + 1) / 3;
    let h = (19 * a + b - d - g + 15) % 30;
    let i = c / 4;
    let k = c % 4;
    let l = (32 + 2 * e + 2 * i - h - k) % 7;
    let m = (a + 11 * h + 22 * l) / 451;
    let month = (h + l - 7 * m + 114) / 31;
    let day = (h + l - 7 * m + 114) % 31 + 1;
    NaiveDate::from_ymd_opt(year, month as u32, day as u32)
}

/// When a holiday falls.
enum When {
    /// A month and a day.
    On(u32, u32),
    /// Days after Easter Sunday (before, when negative).
    Easter(i64),
}

/// A public holiday: when, its name in English and as the country says it.
struct Holiday {
    when: When,
    name: &'static str,
    local: &'static str,
    /// The first year it was one (0: as far back as the list goes).
    since: i32,
    /// The only year it was one (0: every year).
    only: i32,
}

const fn holiday(when: When, name: &'static str, local: &'static str) -> Holiday {
    Holiday {
        when,
        name,
        local,
        since: 0,
        only: 0,
    }
}

const GOOD_FRIDAY: When = When::Easter(-2);
const EASTER_MONDAY: When = When::Easter(1);
const ASCENSION: When = When::Easter(39);
const WHIT_MONDAY: When = When::Easter(50);

const FRANCE: &[Holiday] = &[
    holiday(When::On(1, 1), "New Year's Day", "Jour de l'An"),
    holiday(EASTER_MONDAY, "Easter Monday", "Lundi de Pâques"),
    holiday(When::On(5, 1), "Labour Day", "Fête du Travail"),
    holiday(When::On(5, 8), "Victory in Europe Day", "Victoire 1945"),
    holiday(ASCENSION, "Ascension Day", "Ascension"),
    holiday(WHIT_MONDAY, "Whit Monday", "Lundi de Pentecôte"),
    holiday(When::On(7, 14), "Bastille Day", "Fête nationale"),
    holiday(When::On(8, 15), "Assumption", "Assomption"),
    holiday(When::On(11, 1), "All Saints' Day", "Toussaint"),
    holiday(When::On(11, 11), "Armistice Day", "Armistice 1918"),
    holiday(When::On(12, 25), "Christmas Day", "Noël"),
];

/// What Alsace and Moselle add to the French list.
const ALSACE_MOSELLE: &[Holiday] = &[
    holiday(GOOD_FRIDAY, "Good Friday", "Vendredi saint"),
    holiday(When::On(12, 26), "St. Stephen's Day", "Saint-Étienne"),
];

const BELGIUM: &[Holiday] = &[
    holiday(When::On(1, 1), "New Year's Day", "Nouvel An"),
    holiday(EASTER_MONDAY, "Easter Monday", "Lundi de Pâques"),
    holiday(When::On(5, 1), "Labour Day", "Fête du Travail"),
    holiday(ASCENSION, "Ascension Day", "Ascension"),
    holiday(WHIT_MONDAY, "Whit Monday", "Lundi de Pentecôte"),
    holiday(When::On(7, 21), "National Day", "Fête nationale"),
    holiday(When::On(8, 15), "Assumption", "Assomption"),
    holiday(When::On(11, 1), "All Saints' Day", "Toussaint"),
    holiday(When::On(11, 11), "Armistice Day", "Armistice"),
    holiday(When::On(12, 25), "Christmas Day", "Noël"),
];

const LUXEMBOURG: &[Holiday] = &[
    holiday(When::On(1, 1), "New Year's Day", "Nouvel An"),
    holiday(EASTER_MONDAY, "Easter Monday", "Lundi de Pâques"),
    holiday(When::On(5, 1), "Labour Day", "Fête du Travail"),
    Holiday {
        since: 2019,
        ..holiday(When::On(5, 9), "Europe Day", "Journée de l'Europe")
    },
    holiday(ASCENSION, "Ascension Day", "Ascension"),
    holiday(WHIT_MONDAY, "Whit Monday", "Lundi de Pentecôte"),
    holiday(When::On(6, 23), "National Day", "Fête nationale"),
    holiday(When::On(8, 15), "Assumption", "Assomption"),
    holiday(When::On(11, 1), "All Saints' Day", "Toussaint"),
    holiday(When::On(12, 25), "Christmas Day", "Noël"),
    holiday(When::On(12, 26), "St. Stephen's Day", "Saint-Étienne"),
];

/// The holidays of all of Germany; each state adds its own.
const GERMANY: &[Holiday] = &[
    holiday(When::On(1, 1), "New Year's Day", "Neujahr"),
    holiday(GOOD_FRIDAY, "Good Friday", "Karfreitag"),
    holiday(EASTER_MONDAY, "Easter Monday", "Ostermontag"),
    holiday(When::On(5, 1), "Labour Day", "Tag der Arbeit"),
    holiday(ASCENSION, "Ascension Day", "Christi Himmelfahrt"),
    holiday(WHIT_MONDAY, "Whit Monday", "Pfingstmontag"),
    holiday(
        When::On(10, 3),
        "German Unity Day",
        "Tag der Deutschen Einheit",
    ),
    // The 500 years of the Reformation: a holiday everywhere, once.
    Holiday {
        only: 2017,
        ..holiday(When::On(10, 31), "Reformation Day", "Reformationstag")
    },
    holiday(When::On(12, 25), "Christmas Day", "1. Weihnachtstag"),
    holiday(When::On(12, 26), "St. Stephen's Day", "2. Weihnachtstag"),
];

/// The lists of a country and one of its regions, or why not.
fn holiday_lists(country: &str, region: Option<&str>) -> Result<Vec<&'static [Holiday]>, String> {
    let country = country.trim().to_ascii_uppercase();
    let national = match country.as_str() {
        "FR" => FRANCE,
        "BE" => BELGIUM,
        "LU" => LUXEMBOURG,
        "DE" => GERMANY,
        _ => {
            return Err(format!(
                "no calendar for '{country}' (known: BE, DE, FR, LU)"
            ))
        }
    };
    let mut lists = vec![national];
    if let Some(region) = region {
        let region = region.trim().to_ascii_lowercase().replace([' ', '_'], "-");
        match (country.as_str(), region.as_str()) {
            ("FR", "alsace-moselle") => lists.push(ALSACE_MOSELLE),
            ("FR", _) => {
                return Err(format!(
                    "unknown region '{region}' of FR (known: alsace-moselle)"
                ))
            }
            _ => return Err(format!("{country} has no regions here")),
        }
    }
    Ok(lists)
}

/// `HOLIDAYS(country, year, [options])`: the public holidays of a country
/// in a year (or in each year of an array), as dates (`"2026-05-14"`) in
/// order — what DATE_BUSINESS_DAYS and DATE_ADD_BUSINESS_DAYS take as
/// their holidays.
///
/// Countries: `"FR"`, `"BE"`, `"LU"`, `"DE"` (the days all of Germany
/// has). Options: `region` (`"alsace-moselle"` adds Good Friday and 26
/// December to France's), or the region alone as text; `names: true` gives
/// `{date, name, local_name}` instead of dates.
///
/// The list is today's law applied to the year asked for, with the changes
/// of the last years (Europe Day in Luxembourg from 2019, Reformation Day
/// in Germany in 2017).
fn holidays(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "HOLIDAYS";
    if args.len() < 2 || args.len() > 3 {
        return Err(err(format!(
            "{NAME} requires 2-3 arguments: country, year, [options]"
        )));
    }
    if args[0].is_null() || args[1].is_null() {
        return Ok(Value::Null);
    }
    let Value::String(country) = &args[0] else {
        return Err(err(format!(
            "{NAME}: the country is a two-letter code, like \"FR\""
        )));
    };
    let year = |v: &Value| {
        super::array::as_int(v)
            .filter(|y| HOLIDAY_YEARS.contains(y))
            .map(|y| y as i32)
            .ok_or_else(|| {
                err(format!(
                    "{NAME}: the year is a number from {} to {}, or an array of them",
                    HOLIDAY_YEARS.start(),
                    HOLIDAY_YEARS.end()
                ))
            })
    };
    let mut years = match &args[1] {
        Value::Array(years) if years.len() > MAX_HOLIDAY_YEARS => {
            return Err(err(format!(
                "{NAME}: {MAX_HOLIDAY_YEARS} years at most at once"
            )))
        }
        Value::Array(years) => years.iter().map(year).collect::<DbResult<Vec<_>>>()?,
        one => vec![year(one)?],
    };
    // A year given twice is one year: its days come once, named or not.
    years.sort_unstable();
    years.dedup();
    let (region, names) = match args.get(2) {
        None | Some(Value::Null) => (None, false),
        Some(Value::String(region)) => (Some(region.as_str()), false),
        Some(Value::Object(options)) => {
            if let Some(unknown) = options
                .keys()
                .find(|k| !matches!(k.as_str(), "region" | "names"))
            {
                return Err(err(format!(
                    "{NAME}: unknown option '{unknown}' (known: region, names)"
                )));
            }
            let region = match options.get("region") {
                None | Some(Value::Null) => None,
                Some(Value::String(region)) => Some(region.as_str()),
                Some(_) => return Err(err(format!("{NAME}: the region is text"))),
            };
            let names = match options.get("names") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(names)) => *names,
                Some(_) => return Err(err(format!("{NAME}: names is true or false"))),
            };
            (region, names)
        }
        Some(_) => {
            return Err(err(format!(
                "{NAME}: the options are an object ({{region, names}}) or a region as text"
            )))
        }
    };
    let lists = holiday_lists(country, region).map_err(|why| err(format!("{NAME}: {why}")))?;

    let mut found: Vec<(NaiveDate, &Holiday)> = Vec::new();
    for year in years {
        let sunday = easter(year);
        for day in lists.iter().flat_map(|list| list.iter()) {
            if year < day.since || (day.only != 0 && year != day.only) {
                continue;
            }
            let date = match day.when {
                When::On(month, day) => NaiveDate::from_ymd_opt(year, month, day),
                When::Easter(days) => {
                    sunday.and_then(|sunday| sunday.checked_add_signed(Duration::days(days)))
                }
            };
            if let Some(date) = date {
                found.push((date, day));
            }
        }
    }
    // By date; two holidays on one day (Ascension on 1 May) stay in the
    // order of the list.
    found.sort_by_key(|(date, _)| *date);
    let iso = |date: &NaiveDate| date.format("%Y-%m-%d").to_string();
    Ok(Value::Array(if names {
        found
            .iter()
            .map(
                |(date, day)| json!({"date": iso(date), "name": day.name, "local_name": day.local}),
            )
            .collect()
    } else {
        // A day is listed once, however many holidays fall on it.
        found.dedup_by_key(|(date, _)| *date);
        found
            .iter()
            .map(|(date, _)| Value::String(iso(date)))
            .collect()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, args: &[Value]) -> Value {
        evaluate(name, args).unwrap().unwrap()
    }

    fn next(expr: &str, from: &str) -> Value {
        call("CRON_NEXT", &[json!(expr), json!(from)])
    }

    #[test]
    fn cron_next_in_utc() {
        // 2026-12-05 is a Saturday.
        let from = "2026-12-05T10:15:30Z";
        assert_eq!(next("* * * * *", from), json!("2026-12-05T10:16:00.000Z"));
        assert_eq!(
            next("*/15 * * * *", from),
            json!("2026-12-05T10:30:00.000Z")
        );
        assert_eq!(next("0 * * * *", from), json!("2026-12-05T11:00:00.000Z"));
        assert_eq!(next("30 9 * * *", from), json!("2026-12-06T09:30:00.000Z"));
        assert_eq!(
            next("0 9 * * MON-FRI", from),
            json!("2026-12-07T09:00:00.000Z")
        );
        assert_eq!(next("0 9 * * 1-5", from), json!("2026-12-07T09:00:00.000Z"));
        assert_eq!(next("0 0 1 * *", from), json!("2027-01-01T00:00:00.000Z"));
        assert_eq!(next("0 0 1 jan *", from), json!("2027-01-01T00:00:00.000Z"));
        assert_eq!(
            next("15,45 10 * * *", from),
            json!("2026-12-05T10:45:00.000Z")
        );
        assert_eq!(
            next("5/20 * * * *", from),
            json!("2026-12-05T10:25:00.000Z")
        );
        assert_eq!(
            next("0 8-18/5 * * *", from),
            json!("2026-12-05T13:00:00.000Z")
        );
        // Sunday is 0 and 7.
        assert_eq!(next("0 0 * * 0", from), json!("2026-12-06T00:00:00.000Z"));
        assert_eq!(next("0 0 * * 7", from), json!("2026-12-06T00:00:00.000Z"));
        assert_eq!(next("0 0 * * SUN", from), json!("2026-12-06T00:00:00.000Z"));
        assert_eq!(next("0 0 * * 5-7", from), json!("2026-12-06T00:00:00.000Z"));
        // A range of days that ends on Sunday, by name or as 0.
        assert_eq!(
            next("0 0 * * SAT-SUN", from),
            json!("2026-12-06T00:00:00.000Z")
        );
        assert_eq!(
            next("0 0 * * SAT-SUN", "2026-12-06T00:00:00Z"),
            json!("2026-12-12T00:00:00.000Z")
        );
        assert_eq!(next("0 0 * * 5-0", from), json!("2026-12-06T00:00:00.000Z"));
        assert_eq!(next("@hourly", from), json!("2026-12-05T11:00:00.000Z"));
        assert_eq!(next("@daily", from), json!("2026-12-06T00:00:00.000Z"));
        assert_eq!(next("@weekly", from), json!("2026-12-06T00:00:00.000Z"));
        assert_eq!(next("@monthly", from), json!("2027-01-01T00:00:00.000Z"));
        assert_eq!(next("@Yearly", from), json!("2027-01-01T00:00:00.000Z"));
        // Strictly after: a minute that matches is not its own next.
        assert_eq!(
            next("0 12 * * *", "2026-12-05T12:00:00Z"),
            json!("2026-12-06T12:00:00.000Z")
        );
        assert_eq!(
            next("0 12 * * *", "2026-12-05T11:59:59.999Z"),
            json!("2026-12-05T12:00:00.000Z")
        );
    }

    #[test]
    fn cron_day_of_month_and_day_of_week() {
        let from = "2026-12-05T10:15:30Z";
        // Both given: either. The 13th or a Friday: Friday the 11th.
        assert_eq!(
            next("0 0 13 * FRI", from),
            json!("2026-12-11T00:00:00.000Z")
        );
        // One is `*` (a step is still `*`): both must hold.
        assert_eq!(next("0 0 13 * *", from), json!("2026-12-13T00:00:00.000Z"));
        assert_eq!(next("0 0 * * FRI", from), json!("2026-12-11T00:00:00.000Z"));
        assert_eq!(
            next("0 0 */2 * FRI", from),
            json!("2026-12-11T00:00:00.000Z")
        );
        assert_eq!(next("0 0 ? * FRI", from), json!("2026-12-11T00:00:00.000Z"));
        // The 29th of February waits for a leap year; the 31st of February
        // never comes.
        assert_eq!(next("0 0 29 2 *", from), json!("2028-02-29T00:00:00.000Z"));
        assert_eq!(
            next("0 0 29 2 *", "2096-03-01T00:00:00Z"),
            json!("2104-02-29T00:00:00.000Z")
        );
        assert_eq!(next("0 0 31 2 *", from), Value::Null);
        assert_eq!(next("0 0 31 * *", from), json!("2026-12-31T00:00:00.000Z"));
        assert_eq!(
            next("0 0 31 * *", "2027-01-31T00:00:00Z"),
            json!("2027-03-31T00:00:00.000Z")
        );
    }

    #[test]
    fn cron_in_a_timezone() {
        let paris = |expr: &str, from: &str| {
            call(
                "CRON_NEXT",
                &[json!(expr), json!(from), json!("Europe/Paris")],
            )
        };
        // 9:00 in Paris is 8:00 UTC in winter, 7:00 in summer.
        assert_eq!(
            paris("0 9 * * *", "2026-12-05T10:15:30Z"),
            json!("2026-12-06T08:00:00.000Z")
        );
        assert_eq!(
            paris("0 9 * * *", "2026-07-01T10:15:30Z"),
            json!("2026-07-02T07:00:00.000Z")
        );
        // 2026-03-29: clocks jump from 2:00 to 3:00. 2:30 does not exist
        // that day; the hourly job runs at 1:00 then 3:00.
        assert_eq!(
            paris("30 2 * * *", "2026-03-28T12:00:00Z"),
            json!("2026-03-30T00:30:00.000Z")
        );
        assert_eq!(
            paris("0 * * * *", "2026-03-29T00:30:00Z"),
            json!("2026-03-29T01:00:00.000Z")
        );
        // 2026-10-25: 2:00 to 3:00 comes twice, and so does 2:30: at 0:30
        // then 1:30 UTC, as CRON_MATCHES says of both.
        assert_eq!(
            paris("30 2 * * *", "2026-10-24T12:00:00Z"),
            json!("2026-10-25T00:30:00.000Z")
        );
        assert_eq!(
            paris("30 2 * * *", "2026-10-25T00:30:00Z"),
            json!("2026-10-25T01:30:00.000Z")
        );
        assert_eq!(
            paris("30 2 * * *", "2026-10-25T01:30:00Z"),
            json!("2026-10-26T01:30:00.000Z")
        );
        for at in ["2026-10-25T00:30:00Z", "2026-10-25T01:30:00Z"] {
            assert_eq!(
                call(
                    "CRON_MATCHES",
                    &[json!("30 2 * * *"), json!(at), json!("Europe/Paris")]
                ),
                json!(true)
            );
        }
        // From inside the second pass, a later minute of it still comes.
        assert_eq!(
            paris("45 2 * * *", "2026-10-25T01:40:00Z"),
            json!("2026-10-25T01:45:00.000Z")
        );
        // A job of every hour, or of every half hour, misses none that
        // night, whichever pass it is asked from.
        let mut at = "2026-10-24T23:30:00Z".to_string();
        for expected in ["00:00", "01:00", "02:00", "03:00"] {
            at = paris("0 * * * *", &at).as_str().unwrap().to_string();
            assert_eq!(at, format!("2026-10-25T{expected}:00.000Z"));
        }
        assert_eq!(
            paris("*/30 * * * *", "2026-10-25T00:30:00Z"),
            json!("2026-10-25T01:00:00.000Z")
        );
        // A change of offset between `from` and a far answer: asked in
        // winter, a 9:00 of next summer is 7:00 UTC.
        assert_eq!(
            paris("0 9 14 7 *", "2026-12-05T10:15:30Z"),
            json!("2027-07-14T07:00:00.000Z")
        );
        // Every answer is a minute CRON_MATCHES takes, and no minute
        // before it is: checked minute by minute across both changes.
        for (expr, from, minutes) in [
            ("*/7 1-3 * * *", "2026-03-28T22:00:00Z", 8 * 60),
            ("*/7 1-3 * * *", "2026-10-24T21:00:00Z", 8 * 60),
            ("13 2 * * SUN", "2026-10-24T21:00:00Z", 8 * 60),
        ] {
            let start = parse_datetime(&json!(from)).unwrap();
            let cron = Cron::parse(expr).unwrap();
            let tz: Tz = "Europe/Paris".parse().unwrap();
            for step in 0..minutes {
                let after = start + Duration::minutes(step);
                let slow = (1..=8 * 24 * 60)
                    .map(|ahead| after + Duration::minutes(ahead))
                    .find(|at| cron.matches(at.with_timezone(&tz).naive_local()));
                assert_eq!(cron.next(after, tz), slow, "{expr} after {after}");
            }
        }
    }

    #[test]
    fn cron_past_the_calendar() {
        assert_eq!(
            next("0 0 1 1 *", "9998-06-01T00:00:00Z"),
            json!("9999-01-01T00:00:00.000Z")
        );
        assert_eq!(next("0 0 1 1 *", "9999-12-31T23:59:00Z"), Value::Null);
        assert_eq!(next("* * * * *", "9999-12-31T23:59:00Z"), Value::Null);
    }

    #[test]
    fn cron_matches() {
        let matches = |args: &[Value]| call("CRON_MATCHES", args);
        // A Saturday, 10:15.
        let at = json!("2026-12-05T10:15:30Z");
        assert_eq!(matches(&[json!("15 10 * * *"), at.clone()]), json!(true));
        assert_eq!(matches(&[json!("*/5 * * * SAT"), at.clone()]), json!(true));
        assert_eq!(
            matches(&[json!("* * * * MON-FRI"), at.clone()]),
            json!(false)
        );
        assert_eq!(matches(&[json!("16 10 * * *"), at.clone()]), json!(false));
        assert_eq!(matches(&[json!("* * 5 12 *"), at.clone()]), json!(true));
        assert_eq!(matches(&[json!("* * 6 12 *"), at.clone()]), json!(false));
        // Either day when both are given.
        assert_eq!(matches(&[json!("* * 1 * SAT"), at.clone()]), json!(true));
        assert_eq!(matches(&[json!("* * 5 * MON"), at.clone()]), json!(true));
        assert_eq!(matches(&[json!("* * 1 * MON"), at.clone()]), json!(false));
        // In Paris it is 11:15.
        assert_eq!(
            matches(&[json!("15 11 * * *"), at.clone(), json!("Europe/Paris")]),
            json!(true)
        );
        // A timestamp in milliseconds.
        assert_eq!(
            matches(&[json!("15 10 5 12 *"), json!(1_796_465_730_000_i64)]),
            json!(true)
        );
        // Without a date: now, which `* * * * *` always matches.
        assert_eq!(matches(&[json!("* * * * *")]), json!(true));
        assert!(call("CRON_NEXT", &[json!("* * * * *")]).is_string());
        // A null date is not now: a document without the field gets null.
        assert_eq!(matches(&[json!("* * * * *"), Value::Null]), Value::Null);
        assert_eq!(
            call("CRON_NEXT", &[json!("* * * * *"), Value::Null]),
            Value::Null
        );
        assert_eq!(
            call(
                "CRON_NEXT",
                &[json!("* * * * *"), Value::Null, json!("Europe/Paris")]
            ),
            Value::Null
        );
    }

    #[test]
    fn cron_nulls_and_errors() {
        assert_eq!(call("CRON_NEXT", &[Value::Null]), Value::Null);
        assert_eq!(call("CRON_MATCHES", &[Value::Null, json!(0)]), Value::Null);
        for bad in [
            "",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * 32 * *",
            "* * * 13 *",
            "* * * * 8",
            "* * * FOO *",
            "*/0 * * * *",
            "*/x * * * *",
            "5-1 * * * *",
            "* 22-2 * * *",
            "* * * * 3-1",
            "1,,2 * * * *",
            "1- * * * *",
            "@reboot",
            "-1 * * * *",
        ] {
            let got = evaluate("CRON_NEXT", &[json!(bad), json!(0)]);
            assert!(got.is_err(), "{bad}: {got:?}");
            assert!(evaluate("CRON_MATCHES", &[json!(bad), json!(0)]).is_err());
        }
        let why = |expr: &str| {
            evaluate("CRON_NEXT", &[json!(expr), json!(0)])
                .unwrap_err()
                .to_string()
        };
        assert!(why("* 24 * * *").contains("'24' is not an hour (0 to 23)"));
        assert!(why("60 * * * *").contains("'60' is not a minute (0 to 59)"));
        assert!(why("@reboot").contains("@annually"));
        assert!(evaluate("CRON_NEXT", &[]).is_err());
        assert!(evaluate("CRON_NEXT", &[json!(5)]).is_err());
        assert!(evaluate("CRON_NEXT", &[json!("* * * * *"), json!("not a date")]).is_err());
        assert!(evaluate(
            "CRON_NEXT",
            &[json!("* * * * *"), json!(0), json!("Mars/Olympus")]
        )
        .is_err());
        assert!(evaluate("CRON_NEXT", &[json!("* * * * *"), json!(0), json!(1)]).is_err());
        let long = format!("{} * * * *", "1,".repeat(200));
        assert!(evaluate("CRON_NEXT", &[json!(long), json!(0)]).is_err());
    }

    #[test]
    fn easter_sundays() {
        for (year, month, day) in [
            (1961, 4, 2),
            (2000, 4, 23),
            (2008, 3, 23),
            (2011, 4, 24),
            (2019, 4, 21),
            (2024, 3, 31),
            (2025, 4, 20),
            (2026, 4, 5),
            (2027, 3, 28),
            (2038, 4, 25),
            (2285, 3, 22),
        ] {
            assert_eq!(
                easter(year),
                NaiveDate::from_ymd_opt(year, month, day),
                "{year}"
            );
        }
    }

    #[test]
    fn french_holidays() {
        assert_eq!(
            call("HOLIDAYS", &[json!("FR"), json!(2026)]),
            json!([
                "2026-01-01",
                "2026-04-06",
                "2026-05-01",
                "2026-05-08",
                "2026-05-14",
                "2026-05-25",
                "2026-07-14",
                "2026-08-15",
                "2026-11-01",
                "2026-11-11",
                "2026-12-25"
            ])
        );
        let alsace = json!([
            "2026-01-01",
            "2026-04-03",
            "2026-04-06",
            "2026-05-01",
            "2026-05-08",
            "2026-05-14",
            "2026-05-25",
            "2026-07-14",
            "2026-08-15",
            "2026-11-01",
            "2026-11-11",
            "2026-12-25",
            "2026-12-26"
        ]);
        assert_eq!(
            call(
                "HOLIDAYS",
                &[json!("fr"), json!(2026), json!("Alsace-Moselle")]
            ),
            alsace
        );
        assert_eq!(
            call(
                "HOLIDAYS",
                &[
                    json!("FR"),
                    json!(2026),
                    json!({"region": "alsace_moselle"})
                ]
            ),
            alsace
        );
        // 2008: Ascension fell on 1 May. One date, two names.
        let dates = call("HOLIDAYS", &[json!("FR"), json!(2008)]);
        assert_eq!(dates.as_array().unwrap().len(), 10);
        let named = call(
            "HOLIDAYS",
            &[json!("FR"), json!(2008), json!({"names": true})],
        );
        let first_of_may: Vec<&str> = named
            .as_array()
            .unwrap()
            .iter()
            .filter(|h| h["date"] == "2008-05-01")
            .map(|h| h["local_name"].as_str().unwrap())
            .collect();
        assert_eq!(first_of_may, vec!["Fête du Travail", "Ascension"]);
        assert_eq!(
            named[0],
            json!({"date": "2008-01-01", "name": "New Year's Day", "local_name": "Jour de l'An"})
        );
    }

    #[test]
    fn other_countries_and_several_years() {
        assert_eq!(
            call("HOLIDAYS", &[json!("BE"), json!(2025)]),
            json!([
                "2025-01-01",
                "2025-04-21",
                "2025-05-01",
                "2025-05-29",
                "2025-06-09",
                "2025-07-21",
                "2025-08-15",
                "2025-11-01",
                "2025-11-11",
                "2025-12-25"
            ])
        );
        assert_eq!(
            call("HOLIDAYS", &[json!("DE"), json!(2024)]),
            json!([
                "2024-01-01",
                "2024-03-29",
                "2024-04-01",
                "2024-05-01",
                "2024-05-09",
                "2024-05-20",
                "2024-10-03",
                "2024-12-25",
                "2024-12-26"
            ])
        );
        let count = |country: &str, year: i32| {
            call("HOLIDAYS", &[json!(country), json!(year)])
                .as_array()
                .unwrap()
                .len()
        };
        // Europe Day from 2019; Reformation Day in 2017 only.
        assert_eq!(count("LU", 2018), 10);
        assert_eq!(count("LU", 2019), 11);
        assert_eq!(count("DE", 2016), 9);
        assert_eq!(count("DE", 2017), 10);
        assert_eq!(count("DE", 2018), 9);
        // Several years, in order.
        let two = call("HOLIDAYS", &[json!("FR"), json!([2027, 2026])]);
        let two = two.as_array().unwrap();
        assert_eq!(two.len(), 22);
        assert_eq!(two[0], "2026-01-01");
        assert_eq!(two[21], "2027-12-25");
        assert!(two
            .windows(2)
            .all(|pair| pair[0].as_str() < pair[1].as_str()));
        assert_eq!(call("HOLIDAYS", &[json!("FR"), json!([])]), json!([]));
    }

    #[test]
    fn holidays_nulls_and_errors() {
        assert_eq!(call("HOLIDAYS", &[Value::Null, json!(2026)]), Value::Null);
        assert_eq!(call("HOLIDAYS", &[json!("FR"), Value::Null]), Value::Null);
        assert!(evaluate("HOLIDAYS", &[json!("FR")]).is_err());
        assert!(evaluate("HOLIDAYS", &[json!("US"), json!(2026)]).is_err());
        assert!(evaluate("HOLIDAYS", &[json!(33), json!(2026)]).is_err());
        assert!(evaluate("HOLIDAYS", &[json!("FR"), json!("2026")]).is_err());
        assert!(evaluate("HOLIDAYS", &[json!("FR"), json!(1500)]).is_err());
        assert!(evaluate("HOLIDAYS", &[json!("FR"), json!(2026.5)]).is_err());
        assert!(evaluate("HOLIDAYS", &[json!("FR"), json!(2026), json!("bretagne")]).is_err());
        assert!(evaluate("HOLIDAYS", &[json!("BE"), json!(2026), json!("wallonie")]).is_err());
        assert!(evaluate(
            "HOLIDAYS",
            &[json!("FR"), json!(2026), json!({"regoin": "x"})]
        )
        .is_err());
        assert!(evaluate("HOLIDAYS", &[json!("FR"), json!(2026), json!({"names": 1})]).is_err());
        assert!(evaluate("HOLIDAYS", &[json!("FR"), json!(2026), json!(7)]).is_err());
        let many: Vec<i32> = (2000..2000 + MAX_HOLIDAY_YEARS as i32 + 1).collect();
        assert!(evaluate("HOLIDAYS", &[json!("FR"), json!(many)]).is_err());
        // A whole year written as a float is that year (`ROUND(x)` gives
        // one), and a year given twice counts once, with names too.
        assert_eq!(
            call("HOLIDAYS", &[json!("FR"), json!(2026.0)]),
            call("HOLIDAYS", &[json!("FR"), json!(2026)])
        );
        let twice = call(
            "HOLIDAYS",
            &[json!("FR"), json!([2026, 2026]), json!({"names": true})],
        );
        assert_eq!(twice.as_array().unwrap().len(), 11);
    }
}
