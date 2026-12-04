//! Rules beyond tag-to-tag `Implies` (ONTOLOGY-DESIGN "Rules and constraints"): `Implies`
//! into an attribute value, `ValueImplies`, `Bucket` and the `Requires` constraint, and the
//! bucket labels a `Bucket` derives.

use mimisbrunnr_types::{TagId, Value};

/// A rule's `Target`: a tag, or an attribute value `Attr(key, value)`. As a `Requires`
/// side, a tag naming an attribute key matches any value of it.
#[derive(Debug, Clone, PartialEq)]
pub enum Term {
    Tag(TagId),
    Value(TagId, Value),
}

/// A rule beyond tag-to-tag `Implies`, which lives in the implication DAG.
#[derive(Debug, Clone, PartialEq)]
pub enum ValueRule {
    /// `Implies { from, to: Attr(key, value) }`: every object carrying `from` has the value.
    ImpliesValue { from: TagId, key: TagId, value: Value },
    /// `ValueImplies { key, value, to }`: every object with `Attr(key, value)` has `to`.
    ValueImplies { key: TagId, value: Value, to: Term },
    /// `Bucket { key, out_key, granularity }`: every object with `Attr(key, v)` has
    /// `Attr(out_key, bucket(v))`.
    Bucket { key: TagId, out_key: TagId, granularity: u64 },
    /// `Requires { tag, needs }`: a local write must not leave an object carrying `tag`
    /// without `needs`, both checked against its derived closure.
    Requires { tag: Term, needs: Term },
    /// `RelationTarget { predicate, needs }`: a local write must not add a `predicate` edge
    /// to a target without `needs`, checked against the target's derived closure.
    RelationTarget { predicate: TagId, needs: Term },
}

/// Granularity codes (ONTOLOGY-DESIGN§1): timestamps by calendar unit, integers by
/// power-of-two class.
pub const GRANULARITY_YEAR: u64 = 0;
pub const GRANULARITY_MONTH: u64 = 1;
pub const GRANULARITY_WEEK: u64 = 2;
pub const GRANULARITY_DAY: u64 = 3;
pub const GRANULARITY_HOUR: u64 = 4;
/// `16 + k`: integer classes of width 2ᵏ.
pub const GRANULARITY_POW2_BASE: u64 = 16;

const NANOS_PER_DAY: i64 = 86_400_000_000_000;
const NANOS_PER_HOUR: i64 = 3_600_000_000_000;

/// The bucket `value` falls in at `granularity`: for a timestamp the text label of its UTC
/// year (`2026`), month (`2026-11`), ISO week (`2026-W47`), day (`2026-11-03`) or hour
/// (`2026-11-03T14`); for an integer the lowest value of its class. `None` when the
/// granularity does not apply to the value's type.
pub fn bucket(value: &Value, granularity: u64) -> Option<Value> {
    match (value, granularity) {
        (Value::Timestamp(nanos), GRANULARITY_YEAR..=GRANULARITY_HOUR) => {
            let days = nanos.div_euclid(NANOS_PER_DAY);
            let (year, month, day) = civil_from_days(days);
            Some(Value::Text(match granularity {
                GRANULARITY_YEAR => format!("{year:04}"),
                GRANULARITY_MONTH => format!("{year:04}-{month:02}"),
                GRANULARITY_WEEK => {
                    let (week_year, week) = iso_week(days);
                    format!("{week_year:04}-W{week:02}")
                }
                GRANULARITY_DAY => format!("{year:04}-{month:02}-{day:02}"),
                _ => format!("{year:04}-{month:02}-{day:02}T{:02}", nanos.rem_euclid(NANOS_PER_DAY) / NANOS_PER_HOUR),
            }))
        }
        (Value::Int(number), code) if (GRANULARITY_POW2_BASE..GRANULARITY_POW2_BASE + 63).contains(&code) => {
            let width = 1i64 << (code - GRANULARITY_POW2_BASE);
            Some(Value::Int(number.div_euclid(width) * width))
        }
        _ => None,
    }
}

/// `(year, month, day)` of days since 1970-01-01 (proleptic Gregorian).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_index + 2) / 5 + 1) as u32;
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 } as u32;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// Days since 1970-01-01 of `year-01-01`.
fn days_to_january_first(year: i64) -> i64 {
    let year = year - 1;
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    // March-based day of year of January 1st is 306.
    let day_of_era = 365 * year_of_era + year_of_era / 4 - year_of_era / 100 + 306;
    era * 146_097 + day_of_era - 719_468
}

/// The ISO week-numbering year and week of days since 1970-01-01.
fn iso_week(days: i64) -> (i64, i64) {
    // 1970-01-01 is a Thursday; Monday is 0.
    let weekday = (days + 3).rem_euclid(7);
    let thursday = days - weekday + 3;
    let (year, _, _) = civil_from_days(thursday);
    (year, (thursday - days_to_january_first(year)) / 7 + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(days: i64, hours: i64) -> Value {
        Value::Timestamp(days * NANOS_PER_DAY + hours * NANOS_PER_HOUR)
    }

    fn text(label: &str) -> Option<Value> {
        Some(Value::Text(label.into()))
    }

    #[test]
    fn timestamps_bucket_by_calendar_unit_and_integers_by_power_of_two_class() {
        // 2026-11-03 is day 20 760 since the epoch, a Tuesday in ISO week 45.
        let tuesday = at(20_760, 14);
        assert_eq!(bucket(&tuesday, GRANULARITY_YEAR), text("2026"));
        assert_eq!(bucket(&tuesday, GRANULARITY_MONTH), text("2026-11"));
        assert_eq!(bucket(&tuesday, GRANULARITY_WEEK), text("2026-W45"));
        assert_eq!(bucket(&tuesday, GRANULARITY_DAY), text("2026-11-03"));
        assert_eq!(bucket(&tuesday, GRANULARITY_HOUR), text("2026-11-03T14"));
        assert_eq!(bucket(&at(0, 0), GRANULARITY_DAY), text("1970-01-01"));
        assert_eq!(bucket(&at(-1, 23), GRANULARITY_HOUR), text("1969-12-31T23"));
        // 2027-01-01 is a Friday: it belongs to ISO week 53 of 2026.
        assert_eq!(bucket(&at(20_819, 0), GRANULARITY_WEEK), text("2026-W53"));
        // 2026-01-01 is a Thursday: it belongs to week 1 of 2026.
        assert_eq!(bucket(&at(20_454, 0), GRANULARITY_WEEK), text("2026-W01"));
        // 2024-02-29 exists.
        assert_eq!(bucket(&at(19_782, 0), GRANULARITY_DAY), text("2024-02-29"));
        assert_eq!(bucket(&Value::Int(5_000_000), GRANULARITY_POW2_BASE + 20), Some(Value::Int(4_194_304)));
        assert_eq!(bucket(&Value::Int(-1), GRANULARITY_POW2_BASE + 4), Some(Value::Int(-16)));
        assert_eq!(bucket(&Value::Int(7), GRANULARITY_MONTH), None, "a calendar unit of an integer");
        assert_eq!(bucket(&Value::Text("x".into()), GRANULARITY_YEAR), None);
    }
}
