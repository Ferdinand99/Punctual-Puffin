//! The timesheet and reports as CSV, for a spreadsheet.
//!
//! Every file starts with a UTF-8 byte order mark, so that Excel reads
//! Norwegian letters right. The dialect follows the language of the person
//! who downloads it ([`Dialect::for_lang`]):
//!
//! - Norwegian (`nb`): `;` between the fields and a decimal comma (`7,50`),
//!   as a Norwegian Excel expects;
//! - English: `,` between the fields and a decimal point (`7.50`).
//!
//! The column names are the same in both. Fields are quoted as RFC 4180
//! says (a separator, a quote or a line break in a field), lines end with
//! CRLF, dates are ISO (`2026-12-07`) and clock times are local `HH:MM`.
//!
//! Text that a person typed (descriptions, names, notes) never starts a
//! formula: a field that starts with `=`, `+`, `-`, `@`, a tab or a carriage
//! return gets a `'` in front (the usual guard against CSV injection).
//! Numbers are made here and are written as they are.

use vole_kit::i18n::{self, Lang};

use super::{Mark, Row, Timesheet, kind_text, mark_text, project_text};
use crate::db::Source;
use crate::period;
use crate::reports::{GroupBy, Report};
use crate::summary::AbsenceKind;

/// How the fields and the decimals are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dialect {
    /// The language of the words in the file (weekdays, yes/no, marks).
    pub lang: Lang,
    pub separator: char,
    pub decimal: char,
}

impl Dialect {
    /// Norwegian Excel: `;` and a decimal comma.
    pub const NB: Dialect = Dialect {
        lang: Lang::NB,
        separator: ';',
        decimal: ',',
    };
    /// English: `,` and a decimal point.
    pub const EN: Dialect = Dialect {
        lang: Lang::EN,
        separator: ',',
        decimal: '.',
    };

    /// The dialect of a language: Norwegian for `nb`, English otherwise.
    pub fn for_lang(lang: Lang) -> Dialect {
        if lang == Lang::NB {
            Dialect::NB
        } else {
            Dialect::EN
        }
    }
}

/// The byte order mark every file starts with.
pub const BOM: char = '\u{feff}';

/// The columns of the timesheet file.
pub const TIMESHEET_COLUMNS: [&str; 15] = [
    "date",
    "weekday",
    "kind",
    "project",
    "counts_toward_target",
    "description",
    "start",
    "end",
    "break_minutes",
    "minutes",
    "hours",
    "source",
    "status",
    "note",
    "seconds",
];

/// A field that a person typed: a formula guard, then quoted when needed.
fn text_field(s: &str, d: Dialect) -> String {
    let guarded = match s.chars().next() {
        Some('=' | '+' | '-' | '@' | '\t' | '\r') => format!("'{s}"),
        _ => s.to_string(),
    };
    quoted(&guarded, d)
}

/// RFC 4180: a field with the separator, a quote or a line break is put in
/// quotes, and its quotes are doubled.
fn quoted(s: &str, d: Dialect) -> String {
    if s.contains([d.separator, '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// Hours with two decimals in the dialect: `7,50` or `7.50`. Rounds like
/// the sheet (`period::fmt_hours`).
pub fn hours(seconds: i64, d: Dialect) -> String {
    let hundredths = (i128::from(seconds).abs() * 100 + 1800) / 3600;
    let sign = if seconds < 0 && hundredths > 0 {
        "-"
    } else {
        ""
    };
    format!(
        "{sign}{}{}{:02}",
        hundredths / 100,
        d.decimal,
        hundredths % 100
    )
}

/// Whole minutes, rounded.
fn minutes(seconds: i64) -> String {
    ((seconds + 30).div_euclid(60)).to_string()
}

fn yes_no(b: bool, d: Dialect) -> &'static str {
    match (b, d.lang == Lang::NB) {
        (true, true) => "ja",
        (false, true) => "nei",
        (true, false) => "yes",
        (false, false) => "no",
    }
}

fn weekday(date: jiff::civil::Date, d: Dialect) -> &'static str {
    if d.lang == Lang::NB {
        period::weekday_short_nb(date)
    } else {
        i18n::weekday_name_in(d.lang, date.weekday().to_monday_one_offset(), false)
    }
}

/// One line of fields; the fields are already written.
fn line(out: &mut String, fields: &[String], d: Dialect) {
    let sep = d.separator.to_string();
    out.push_str(&fields.join(&sep));
    out.push_str("\r\n");
}

fn header(out: &mut String, names: &[&str], d: Dialect) {
    line(
        out,
        &names.iter().map(|n| (*n).to_string()).collect::<Vec<_>>(),
        d,
    );
}

/// The marks of a row in words, joined (the same words as the sheet).
fn marks_text(marks: &[Mark], d: Dialect) -> String {
    marks
        .iter()
        .map(|m| mark_text(d.lang, m))
        .collect::<Vec<_>>()
        .join(". ")
}

/// The timesheet as CSV: one line per row of the sheet (absences and work,
/// day by day, in the sheet's order) under [`TIMESHEET_COLUMNS`].
///
/// - `kind` is `work`, `holiday` or `sickness`.
/// - `minutes` and `hours` are rounded from the row's seconds; `seconds` is
///   exact, so a sum over the file matches the sheet's sums.
/// - `source` is how the entry was made (`manual`, `timer`, `zone`,
///   `workout`, `import`), `absence` for an absence.
/// - `status` is `ok`, `needs_review` or `running` (a running entry has no
///   end, no time and is not in the sheet's sums).
/// - `note` holds the marks in words.
pub fn timesheet_csv(ts: &Timesheet, d: Dialect) -> String {
    let mut out = String::new();
    out.push(BOM);
    header(&mut out, &TIMESHEET_COLUMNS, d);
    for w in &ts.weeks {
        for day in &w.days {
            for r in &day.rows {
                let fields = match r {
                    Row::Work {
                        project,
                        counts,
                        from,
                        to,
                        break_min,
                        seconds,
                        description,
                        marks,
                        source,
                    } => {
                        let running = marks.contains(&Mark::Running);
                        let review = marks.iter().any(|m| matches!(m, Mark::NeedsReview(_)));
                        let status = if running {
                            "running"
                        } else if review {
                            "needs_review"
                        } else {
                            "ok"
                        };
                        vec![
                            day.date.to_string(),
                            weekday(day.date, d).to_string(),
                            "work".to_string(),
                            text_field(&project_text(d.lang, project.as_deref()), d),
                            yes_no(*counts, d).to_string(),
                            text_field(description.trim(), d),
                            from.clone(),
                            // `02:00 (+1)` with a plain space in the file.
                            quoted(&to.replace('\u{a0}', " "), d),
                            break_min.to_string(),
                            if running {
                                String::new()
                            } else {
                                minutes(*seconds)
                            },
                            if running {
                                String::new()
                            } else {
                                hours(*seconds, d)
                            },
                            source_name(*source).to_string(),
                            status.to_string(),
                            text_field(&marks_text(marks, d), d),
                            if running {
                                String::new()
                            } else {
                                seconds.to_string()
                            },
                        ]
                    }
                    Row::Absence {
                        kind,
                        full_day,
                        seconds,
                        note,
                        marks,
                    } => {
                        let review = marks.iter().any(|m| matches!(m, Mark::NeedsReview(_)));
                        vec![
                            day.date.to_string(),
                            weekday(day.date, d).to_string(),
                            match kind {
                                AbsenceKind::Holiday => "holiday",
                                AbsenceKind::Sickness => "sickness",
                            }
                            .to_string(),
                            text_field(&kind_text(d.lang, *kind, *full_day), d),
                            yes_no(true, d).to_string(),
                            text_field(note.trim(), d),
                            String::new(),
                            String::new(),
                            String::new(),
                            minutes(*seconds),
                            hours(*seconds, d),
                            "absence".to_string(),
                            if review { "needs_review" } else { "ok" }.to_string(),
                            text_field(&marks_text(marks, d), d),
                            seconds.to_string(),
                        ]
                    }
                };
                line(&mut out, &fields, d);
            }
        }
    }
    out
}

fn source_name(s: Source) -> &'static str {
    s.as_str()
}

/// The name of the label column of a report.
fn group_column(g: GroupBy) -> &'static str {
    match g {
        GroupBy::Project => "project",
        GroupBy::Client => "client",
        GroupBy::Tag => "tag",
        GroupBy::Person => "person",
        GroupBy::Day => "date",
        GroupBy::Week => "week",
    }
}

/// A report as CSV, in the report's dialect: `row` is `item` for each row and `total` for the last
/// line, which is the sum of the entries (with tags, an entry with two tags
/// is on two rows but in the total once). A day is written as an ISO date
/// and a week as `2026-W50`.
pub fn report_csv(r: &Report, d: Dialect) -> String {
    let mut out = String::new();
    out.push(BOM);
    header(
        &mut out,
        &[
            "row",
            group_column(r.group_by),
            "hours",
            "counted_hours",
            "seconds",
            "counted_seconds",
        ],
        d,
    );
    for row in &r.rows {
        line(
            &mut out,
            &[
                "item".to_string(),
                // The plain key (a name, an ISO date, `2026-W50`); "no
                // project" and the like by their label.
                text_field(
                    if row.key.is_empty() {
                        &row.label
                    } else {
                        &row.key
                    },
                    d,
                ),
                hours(row.seconds, d),
                hours(row.counted_s, d),
                row.seconds.to_string(),
                row.counted_s.to_string(),
            ],
            d,
        );
    }
    line(
        &mut out,
        &[
            "total".to_string(),
            String::new(),
            hours(r.total_s, d),
            hours(r.counted_s, d),
            r.total_s.to_string(),
            r.counted_s.to_string(),
        ],
        d,
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formulas_get_a_quote_and_separators_get_quotes() {
        let nb = Dialect::NB;
        assert_eq!(text_field("=SUM(A1)", nb), "'=SUM(A1)");
        assert_eq!(text_field("+47 123", nb), "'+47 123");
        assert_eq!(text_field("-x", nb), "'-x");
        assert_eq!(text_field("@cmd", nb), "'@cmd");
        assert_eq!(text_field("a; b", nb), "\"a; b\"");
        assert_eq!(text_field("a, b", nb), "a, b");
        assert_eq!(text_field("a, \"b\"", Dialect::EN), "\"a, \"\"b\"\"\"");
        assert_eq!(text_field("one\ntwo", nb), "\"one\ntwo\"");
        assert_eq!(text_field("Praksis", nb), "Praksis");
    }

    #[test]
    fn hours_follow_the_dialect() {
        assert_eq!(hours(27_000, Dialect::NB), "7,50");
        assert_eq!(hours(27_000, Dialect::EN), "7.50");
        assert_eq!(hours(0, Dialect::EN), "0.00");
        assert_eq!(hours(26_400, Dialect::NB), "7,33");
        assert_eq!(minutes(89), "1");
        assert_eq!(minutes(90), "2");
    }
}
