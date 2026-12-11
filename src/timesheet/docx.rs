//! The timesheet as a Word file (Office Open XML, `.docx`), always in
//! Norwegian: A4 portrait, 2 cm margins, Calibri 10 pt (tables 9 pt), a
//! table per ISO week with the week's sums under it, the sums for the period,
//! the hours per project, the vacation balance, an optional signature line
//! and "Side X av Y" at the foot of each page.
//!
//! The package is written by hand: a handful of small XML parts in a ZIP
//! container (deflate from `flate2`, checksums from `crc32fast`, both already
//! in the dependency tree). It sticks to the plain WordprocessingML that Word,
//! LibreOffice and Pages all read: no themes, no numbering, no images.

use std::io::Write as _;

use jiff::civil;
use vole_kit::i18n::{self, Lang};

use super::{
    DayBlock, Mark, Row, Timesheet, WeekBlock, kind_text, note_text, project_text, sum_lines,
    target_days, vacation_line, week_title,
};
use crate::period;
use crate::summary::Totals;

/// The Word file of `ts`.
pub fn render(ts: &Timesheet) -> Vec<u8> {
    let dt = ts.generated_at.datetime();
    let created = ts
        .generated_at
        .timestamp()
        .strftime("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let parts: [(&str, String); 9] = [
        ("[Content_Types].xml", CONTENT_TYPES.to_string()),
        ("_rels/.rels", ROOT_RELS.to_string()),
        ("docProps/core.xml", core_xml(&created)),
        ("docProps/app.xml", APP_XML.to_string()),
        ("word/_rels/document.xml.rels", DOCUMENT_RELS.to_string()),
        ("word/document.xml", document_xml(ts)),
        ("word/styles.xml", STYLES.to_string()),
        ("word/settings.xml", SETTINGS.to_string()),
        ("word/footer1.xml", footer_xml()),
    ];
    let mut zip = ZipWriter::new(dos_time(dt));
    for (name, xml) in &parts {
        zip.add(name, xml.as_bytes());
    }
    zip.finish()
}

// ---------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------

fn t(key: &'static str) -> &'static str {
    i18n::t_in(Lang::NB, key)
}

fn tf(key: &'static str, args: &[(&str, &str)]) -> String {
    i18n::interpolate(t(key), args)
}

fn tn(key: &'static str, n: usize) -> String {
    i18n::tn_in(Lang::NB, key, i64::try_from(n).unwrap_or(i64::MAX))
}

// ---------------------------------------------------------------------------
// XML
// ---------------------------------------------------------------------------

/// `s` escaped for XML text and attributes, without characters XML 1.0 does
/// not allow (control characters other than tab, newline and return).
fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(c),
            c if (c as u32) < 0x20 => {}
            '\u{fffe}' | '\u{ffff}' => {}
            c => out.push(c),
        }
    }
    out
}

/// How a run of text looks.
#[derive(Clone, Copy, Default)]
struct Look {
    bold: bool,
    /// Half-points (`20` = 10 pt); `None` = the paragraph's default.
    size: Option<u32>,
    /// Hex colour, `C00000`.
    color: Option<&'static str>,
}

/// A run with `text`; line breaks in the text become `<w:br/>`.
fn run(text: &str, look: Look) -> String {
    let mut props = String::new();
    if look.bold {
        props.push_str("<w:b/><w:bCs/>");
    }
    if let Some(c) = look.color {
        props.push_str(&format!("<w:color w:val=\"{c}\"/>"));
    }
    if let Some(sz) = look.size {
        props.push_str(&format!("<w:sz w:val=\"{sz}\"/><w:szCs w:val=\"{sz}\"/>"));
    }
    let mut out = String::from("<w:r>");
    if !props.is_empty() {
        out.push_str(&format!("<w:rPr>{props}</w:rPr>"));
    }
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push_str("<w:br/>");
        }
        // A tab is its own element in WordprocessingML.
        for (j, piece) in line.split('\t').enumerate() {
            if j > 0 {
                out.push_str("<w:tab/>");
            }
            if !piece.is_empty() || line.is_empty() {
                out.push_str(&format!("<w:t xml:space=\"preserve\">{}</w:t>", esc(piece)));
            }
        }
    }
    out.push_str("</w:r>");
    out
}

/// How a paragraph sits.
#[derive(Clone, Copy, Default)]
struct Place {
    /// Space before and after, in twentieths of a point.
    before: u32,
    after: u32,
    keep_next: bool,
    right: bool,
}

fn para(runs: &str, place: Place) -> String {
    let mut props = String::new();
    if place.keep_next {
        props.push_str("<w:keepNext/>");
    }
    props.push_str(&format!(
        "<w:spacing w:before=\"{}\" w:after=\"{}\"/>",
        place.before, place.after
    ));
    if place.right {
        props.push_str("<w:jc w:val=\"right\"/>");
    }
    format!("<w:p><w:pPr>{props}</w:pPr>{runs}</w:p>")
}

/// One paragraph of plain text.
fn text_para(text: &str, look: Look, place: Place) -> String {
    para(&run(text, look), place)
}

/// One table cell.
struct Cell {
    text: String,
    right: bool,
}

fn cell(text: impl Into<String>) -> Cell {
    Cell {
        text: text.into(),
        right: false,
    }
}

fn num(text: impl Into<String>) -> Cell {
    Cell {
        text: text.into(),
        right: true,
    }
}

/// How a table row looks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// The column heads: bold, shaded, repeated on each page.
    Head,
    Plain,
    /// A sum: bold.
    Sum,
}

const TABLE_SIZE: u32 = 18;

/// What a table keeps on one page.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Keep {
    /// The whole table (a short one: the sums).
    All,
    /// The head with the first row, and each day's rows with its sum.
    Days,
    /// As `Days`, and the last row with what follows (a week's sums).
    DaysThenNext,
}

fn table(widths: &[u32], rows: &[(Kind, Vec<Cell>)], keep: Keep) -> String {
    let total: u32 = widths.iter().sum();
    let mut out = format!(
        "<w:tbl><w:tblPr><w:tblStyle w:val=\"PuffinTable\"/><w:tblW w:w=\"{total}\" w:type=\"dxa\"/>\
         <w:tblLayout w:type=\"fixed\"/><w:tblLook w:val=\"0020\" w:firstRow=\"1\" w:lastRow=\"0\" \
         w:firstColumn=\"0\" w:lastColumn=\"0\" w:noHBand=\"1\" w:noVBand=\"1\"/></w:tblPr><w:tblGrid>"
    );
    for w in widths {
        out.push_str(&format!("<w:gridCol w:w=\"{w}\"/>"));
    }
    out.push_str("</w:tblGrid>");
    for (i, (kind, cells)) in rows.iter().enumerate() {
        let keep_next = match keep {
            Keep::All => i + 1 < rows.len(),
            Keep::Days => *kind != Kind::Sum,
            Keep::DaysThenNext => *kind != Kind::Sum || i + 1 == rows.len(),
        };
        out.push_str("<w:tr><w:trPr><w:cantSplit/>");
        if *kind == Kind::Head {
            out.push_str("<w:tblHeader/>");
        }
        out.push_str("</w:trPr>");
        for (c, w) in cells.iter().zip(widths) {
            out.push_str(&format!(
                "<w:tc><w:tcPr><w:tcW w:w=\"{w}\" w:type=\"dxa\"/>"
            ));
            if *kind == Kind::Head {
                out.push_str("<w:shd w:val=\"clear\" w:color=\"auto\" w:fill=\"EDEDED\"/>");
            }
            out.push_str("</w:tcPr>");
            let look = Look {
                bold: *kind != Kind::Plain,
                size: Some(TABLE_SIZE),
                color: None,
            };
            out.push_str(&para(
                &run(&c.text, look),
                Place {
                    right: c.right,
                    keep_next,
                    ..Place::default()
                },
            ));
            out.push_str("</w:tc>");
        }
        out.push_str("</w:tr>");
    }
    out.push_str("</w:tbl>");
    out
}

// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

/// A4 portrait with 2 cm margins: the text is 9638 twips wide.
const PAGE_W: u32 = 11906;
const PAGE_H: u32 = 16838;
const MARGIN: u32 = 1134;
const TEXT_W: u32 = PAGE_W - 2 * MARGIN;

/// Dato | Aktivitet | Fra | Til | Pause | Timer | Merknad, about
/// 12/22/8/10/8/8/32 % ("Til" holds `02:00 (+1)` on one line).
const WEEK_COLS: [u32; 7] = [1157, 2120, 771, 964, 771, 771, 3084];
/// The sums under a week and for the period.
const SUM_COLS: [u32; 2] = [3855, 1542];
/// Prosjekt | Timer | Teller mot ukemålet.
const PROJECT_COLS: [u32; 3] = [4819, 1542, 3277];

const fn width(cols: &[u32]) -> u32 {
    let (mut sum, mut i) = (0, 0);
    while i < cols.len() {
        sum += cols[i];
        i += 1;
    }
    sum
}

// The wide tables fill the text width exactly.
const _: () = assert!(width(&WEEK_COLS) == TEXT_W && width(&PROJECT_COLS) == TEXT_W);

const RED: &str = "C00000";

fn heading(text: &str) -> String {
    text_para(
        text,
        Look {
            bold: true,
            size: Some(24),
            color: None,
        },
        Place {
            before: 240,
            after: 80,
            keep_next: true,
            right: false,
        },
    )
}

fn plain(text: &str) -> String {
    text_para(
        text,
        Look::default(),
        Place {
            after: 40,
            ..Place::default()
        },
    )
}

/// An empty paragraph: Word joins two tables that touch.
fn gap() -> String {
    para(
        "",
        Place {
            after: 60,
            ..Place::default()
        },
    )
}

fn document_xml(ts: &Timesheet) -> String {
    let mut body = String::new();
    body.push_str(&text_para(
        t("sheet.title"),
        Look {
            bold: true,
            size: Some(32),
            color: None,
        },
        Place {
            after: 120,
            ..Place::default()
        },
    ));
    body.push_str(&plain(&tf("sheet.name", &[("name", &ts.person)])));
    body.push_str(&plain(&tf(
        "sheet.period",
        &[
            ("from", &period::fmt_date_nb(ts.from)),
            ("to", &period::fmt_date_nb(ts.to)),
        ],
    )));
    if let Some(min) = ts.weekly_target_min {
        body.push_str(&plain(&tf(
            "sheet.target",
            &[("hours", &period::fmt_hours(min * 60))],
        )));
    } else if ts.target_varies {
        body.push_str(&plain(t("sheet.target_varies")));
    }
    let made = ts.generated_at.datetime();
    body.push_str(&plain(&tf(
        "sheet.made",
        &[
            ("date", &period::fmt_date_nb(made.date())),
            ("time", &format!("{:02}:{:02}", made.hour(), made.minute())),
        ],
    )));
    let draft = Look {
        bold: true,
        size: None,
        color: Some(RED),
    };
    let draft_place = Place {
        before: 80,
        after: 40,
        ..Place::default()
    };
    if ts.needs_review > 0 {
        body.push_str(&text_para(
            &tn("sheet.draft_unchecked", ts.needs_review),
            draft,
            draft_place,
        ));
    }
    if ts.running > 0 {
        body.push_str(&text_para(
            &tn("sheet.draft_running", ts.running),
            draft,
            draft_place,
        ));
    }

    for w in &ts.weeks {
        body.push_str(&week_xml(w));
    }

    body.push_str(&heading(t("sheet.period_title")));
    body.push_str(&sums_table(&ts.totals, None));
    body.push_str(&gap());

    body.push_str(&heading(t("sheet.projects_title")));
    body.push_str(&projects_table(ts));
    body.push_str(&gap());

    for v in &ts.vacation {
        if let Some(line) = vacation_line(Lang::NB, v, &period::fmt_date_nb(v.as_of)) {
            body.push_str(&plain(&line));
        }
    }

    // How the hours are counted (rows may look a minute off).
    body.push_str(&text_para(
        t("sheet.footnote"),
        Look {
            size: Some(16),
            ..Look::default()
        },
        Place {
            before: 120,
            ..Place::default()
        },
    ));

    if ts.signature {
        body.push_str(&text_para(
            t("sheet.signature"),
            Look::default(),
            Place {
                before: 720,
                ..Place::default()
            },
        ));
    }

    body.push_str(&format!(
        "<w:sectPr><w:footerReference w:type=\"default\" r:id=\"rIdFooter\"/>\
         <w:pgSz w:w=\"{PAGE_W}\" w:h=\"{PAGE_H}\"/>\
         <w:pgMar w:top=\"{MARGIN}\" w:right=\"{MARGIN}\" w:bottom=\"{MARGIN}\" w:left=\"{MARGIN}\" \
         w:header=\"567\" w:footer=\"567\" w:gutter=\"0\"/></w:sectPr>"
    ));
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <w:document xmlns:w=\"{W}\" xmlns:r=\"{R}\"><w:body>{body}</w:body></w:document>"
    )
}

fn week_xml(w: &WeekBlock) -> String {
    let mut out = heading(&week_title(Lang::NB, w));
    let mut rows: Vec<(Kind, Vec<Cell>)> = vec![(
        Kind::Head,
        vec![
            cell(t("sheet.col_date")),
            cell(t("sheet.col_activity")),
            cell(t("sheet.col_from")),
            cell(t("sheet.col_to")),
            cell(t("sheet.col_break")),
            num(t("sheet.col_hours")),
            cell(t("sheet.col_note")),
        ],
    )];
    for d in &w.days {
        day_rows(d, &mut rows);
    }
    // The week's sums never stand alone at the top of a page: the last day
    // and the gap keep with them.
    out.push_str(&table(&WEEK_COLS, &rows, Keep::DaysThenNext));
    out.push_str(&para(
        "",
        Place {
            after: 60,
            keep_next: true,
            ..Place::default()
        },
    ));
    out.push_str(&sums_table(&w.totals, Some(target_days(w))));
    out.push_str(&gap());
    out
}

fn day_label(d: civil::Date) -> String {
    format!(
        "{} {:02}.{:02}",
        period::weekday_short_nb(d),
        d.day(),
        d.month()
    )
}

fn day_rows(d: &DayBlock, rows: &mut Vec<(Kind, Vec<Cell>)>) {
    let label = day_label(d.date);
    if d.rows.is_empty() {
        let note = if d.holiday {
            t("sheet.public_holiday")
        } else {
            ""
        };
        rows.push((
            Kind::Plain,
            vec![
                cell(label),
                cell("\u{2013}"),
                cell(""),
                cell(""),
                cell(""),
                num(period::fmt_hours(0)),
                cell(note),
            ],
        ));
        return;
    }
    for (i, r) in d.rows.iter().enumerate() {
        let date = if i == 0 { label.clone() } else { String::new() };
        let cells = match r {
            Row::Work {
                project,
                from,
                to,
                break_min,
                seconds,
                description,
                marks,
                ..
            } => {
                let running = marks.contains(&Mark::Running);
                vec![
                    cell(date),
                    cell(project_text(Lang::NB, project.as_deref())),
                    cell(from.clone()),
                    cell(to.clone()),
                    cell(if *break_min > 0 {
                        tf("sheet.break_min", &[("n", &break_min.to_string())])
                    } else {
                        String::new()
                    }),
                    num(if running {
                        "\u{2013}".to_string()
                    } else {
                        period::fmt_hours(*seconds)
                    }),
                    cell(note_text(Lang::NB, description, marks)),
                ]
            }
            Row::Absence {
                kind,
                full_day,
                seconds,
                note,
                marks,
            } => vec![
                cell(date),
                cell(kind_text(Lang::NB, *kind, *full_day)),
                cell(""),
                cell(""),
                cell(""),
                num(period::fmt_hours(*seconds)),
                cell(note_text(Lang::NB, note, marks)),
            ],
        };
        rows.push((Kind::Plain, cells));
    }
    let mut notes = Vec::new();
    if d.holiday_absence {
        notes.push(t("sheet.holiday_absence"));
    } else if d.holiday {
        notes.push(t("sheet.public_holiday"));
    }
    if d.conflict {
        notes.push(t("sheet.conflict"));
    }
    if d.only_uncounted() {
        notes.push(t("sheet.not_counted_day"));
    }
    rows.push((
        Kind::Sum,
        vec![
            cell(""),
            cell(t("sheet.day_sum")),
            cell(""),
            cell(""),
            cell(""),
            num(period::fmt_hours(d.sum_s())),
            cell(notes.join(". ")),
        ],
    ));
}

/// The sums under a week (with its target days) or for the whole period
/// (`None`).
fn sums_table(totals: &Totals, days: Option<super::TargetDays>) -> String {
    let rows: Vec<(Kind, Vec<Cell>)> = sum_lines(Lang::NB, totals, days)
        .into_iter()
        .map(|l| {
            (
                if l.strong { Kind::Sum } else { Kind::Plain },
                vec![cell(l.label), num(l.value)],
            )
        })
        .collect();
    table(&SUM_COLS, &rows, Keep::All)
}

fn projects_table(ts: &Timesheet) -> String {
    let mut rows: Vec<(Kind, Vec<Cell>)> = vec![(
        Kind::Head,
        vec![
            cell(t("sheet.col_project")),
            num(t("sheet.col_hours")),
            cell(t("sheet.col_counts")),
        ],
    )];
    let mut sum = 0;
    for p in &ts.projects {
        sum += p.seconds;
        rows.push((
            Kind::Plain,
            vec![
                cell(project_text(Lang::NB, p.name.as_deref())),
                num(period::fmt_hours(p.seconds)),
                cell(if p.counts {
                    t("sheet.yes")
                } else {
                    t("sheet.no")
                }),
            ],
        ));
    }
    rows.push((
        Kind::Sum,
        vec![
            cell(t("sheet.total")),
            num(period::fmt_hours(sum)),
            cell(""),
        ],
    ));
    table(&PROJECT_COLS, &rows, Keep::Days)
}

/// A field (`PAGE`, `NUMPAGES`) in `size` half-points, with `1` as its shown
/// value until the reader works it out.
fn field(instr: &str, size: u32) -> String {
    let p = format!("<w:rPr><w:sz w:val=\"{size}\"/><w:szCs w:val=\"{size}\"/></w:rPr>");
    format!(
        "<w:r>{p}<w:fldChar w:fldCharType=\"begin\"/></w:r>\
         <w:r>{p}<w:instrText xml:space=\"preserve\"> {instr} </w:instrText></w:r>\
         <w:r>{p}<w:fldChar w:fldCharType=\"separate\"/></w:r>\
         <w:r>{p}<w:t>1</w:t></w:r>\
         <w:r>{p}<w:fldChar w:fldCharType=\"end\"/></w:r>"
    )
}

/// "Side X av Y" in the middle of the foot of each page.
fn footer_xml() -> String {
    let text = t("sheet.page_of");
    let mut runs = String::new();
    // The text around {page} and {pages}, in the catalog's order.
    let (before, rest) = text.split_once("{page}").unwrap_or((text, ""));
    let (middle, after) = rest.split_once("{pages}").unwrap_or((rest, ""));
    const FOOT_SIZE: u32 = 16;
    let small = Look {
        size: Some(FOOT_SIZE),
        ..Look::default()
    };
    runs.push_str(&run(before, small));
    runs.push_str(&field("PAGE", FOOT_SIZE));
    runs.push_str(&run(middle, small));
    runs.push_str(&field("NUMPAGES", FOOT_SIZE));
    runs.push_str(&run(after, small));
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <w:ftr xmlns:w=\"{W}\" xmlns:r=\"{R}\"><w:p><w:pPr><w:jc w:val=\"center\"/></w:pPr>{runs}</w:p></w:ftr>"
    )
}

fn core_xml(created: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <cp:coreProperties xmlns:cp=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:dcterms=\"http://purl.org/dc/terms/\" \
         xmlns:dcmitype=\"http://purl.org/dc/dcmitype/\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">\
         <dc:title>{}</dc:title><dc:language>nb-NO</dc:language>\
         <dcterms:created xsi:type=\"dcterms:W3CDTF\">{created}</dcterms:created>\
         <dcterms:modified xsi:type=\"dcterms:W3CDTF\">{created}</dcterms:modified>\
         </cp:coreProperties>",
        esc(t("sheet.title"))
    )
}

const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

const CONTENT_TYPES: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
<Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
<Default Extension=\"xml\" ContentType=\"application/xml\"/>\
<Override PartName=\"/word/document.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/>\
<Override PartName=\"/word/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml\"/>\
<Override PartName=\"/word/settings.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.settings+xml\"/>\
<Override PartName=\"/word/footer1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.footer+xml\"/>\
<Override PartName=\"/docProps/core.xml\" ContentType=\"application/vnd.openxmlformats-package.core-properties+xml\"/>\
<Override PartName=\"/docProps/app.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.extended-properties+xml\"/>\
</Types>";

const ROOT_RELS: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"word/document.xml\"/>\
<Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties\" Target=\"docProps/core.xml\"/>\
<Relationship Id=\"rId3\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/extended-properties\" Target=\"docProps/app.xml\"/>\
</Relationships>";

const DOCUMENT_RELS: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rIdStyles\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/>\
<Relationship Id=\"rIdSettings\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/settings\" Target=\"settings.xml\"/>\
<Relationship Id=\"rIdFooter\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/footer\" Target=\"footer1.xml\"/>\
</Relationships>";

const APP_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Properties xmlns=\"http://schemas.openxmlformats.org/officeDocument/2006/extended-properties\">\
<Application>Punctual Puffin</Application></Properties>";

const SETTINGS: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<w:settings xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">\
<w:defaultTabStop w:val=\"708\"/>\
<w:characterSpacingControl w:val=\"doNotCompress\"/>\
<w:compat><w:compatSetting w:name=\"compatibilityMode\" w:uri=\"http://schemas.microsoft.com/office/word\" w:val=\"15\"/></w:compat>\
</w:settings>";

const STYLES: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<w:styles xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">\
<w:docDefaults><w:rPrDefault><w:rPr>\
<w:rFonts w:ascii=\"Calibri\" w:hAnsi=\"Calibri\" w:eastAsia=\"Calibri\" w:cs=\"Calibri\"/>\
<w:sz w:val=\"20\"/><w:szCs w:val=\"20\"/><w:lang w:val=\"nb-NO\" w:eastAsia=\"en-US\" w:bidi=\"ar-SA\"/>\
</w:rPr></w:rPrDefault>\
<w:pPrDefault><w:pPr><w:spacing w:after=\"0\" w:line=\"259\" w:lineRule=\"auto\"/></w:pPr></w:pPrDefault>\
</w:docDefaults>\
<w:style w:type=\"paragraph\" w:default=\"1\" w:styleId=\"Normal\"><w:name w:val=\"Normal\"/><w:qFormat/></w:style>\
<w:style w:type=\"table\" w:default=\"1\" w:styleId=\"TableNormal\"><w:name w:val=\"Normal Table\"/>\
<w:tblPr><w:tblInd w:w=\"0\" w:type=\"dxa\"/><w:tblCellMar><w:top w:w=\"0\" w:type=\"dxa\"/>\
<w:left w:w=\"108\" w:type=\"dxa\"/><w:bottom w:w=\"0\" w:type=\"dxa\"/><w:right w:w=\"108\" w:type=\"dxa\"/>\
</w:tblCellMar></w:tblPr></w:style>\
<w:style w:type=\"table\" w:styleId=\"PuffinTable\"><w:name w:val=\"Puffin Table\"/><w:basedOn w:val=\"TableNormal\"/>\
<w:tblPr><w:tblBorders>\
<w:top w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"A6A6A6\"/>\
<w:left w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"A6A6A6\"/>\
<w:bottom w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"A6A6A6\"/>\
<w:right w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"A6A6A6\"/>\
<w:insideH w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"A6A6A6\"/>\
<w:insideV w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"A6A6A6\"/>\
</w:tblBorders><w:tblCellMar><w:top w:w=\"28\" w:type=\"dxa\"/><w:left w:w=\"85\" w:type=\"dxa\"/>\
<w:bottom w:w=\"28\" w:type=\"dxa\"/><w:right w:w=\"85\" w:type=\"dxa\"/></w:tblCellMar></w:tblPr></w:style>\
</w:styles>";

// ---------------------------------------------------------------------------
// The ZIP container
// ---------------------------------------------------------------------------

/// The MS-DOS date and time ZIP stores for each file (local time, two-second
/// steps, from 1980).
fn dos_time(dt: civil::DateTime) -> (u16, u16) {
    let year = (i32::from(dt.year()) - 1980).clamp(0, 127) as u16;
    let date = (year << 9) | ((dt.month() as u16) << 5) | dt.day() as u16;
    let time = ((dt.hour() as u16) << 11) | ((dt.minute() as u16) << 5) | (dt.second() as u16 / 2);
    (time, date)
}

/// A ZIP archive of a few small files, deflated, written in memory. Only
/// what a `.docx` needs: no ZIP64, no encryption, ASCII names.
struct ZipWriter {
    out: Vec<u8>,
    central: Vec<u8>,
    count: u16,
    time: u16,
    date: u16,
}

impl ZipWriter {
    fn new((time, date): (u16, u16)) -> Self {
        ZipWriter {
            out: Vec::new(),
            central: Vec::new(),
            count: 0,
            time,
            date,
        }
    }

    fn add(&mut self, name: &str, data: &[u8]) {
        let mut crc = crc32fast::Hasher::new();
        crc.update(data);
        let crc = crc.finalize();
        let mut enc =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(data).expect("writing to memory");
        let packed = enc.finish().expect("writing to memory");
        let offset = u32::try_from(self.out.len()).expect("a timesheet is far below 4 GB");
        let (csize, usize_) = (packed.len() as u32, data.len() as u32);
        let name_len = name.len() as u16;

        // Local file header.
        let o = &mut self.out;
        o.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        o.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        o.extend_from_slice(&0u16.to_le_bytes()); // flags
        o.extend_from_slice(&8u16.to_le_bytes()); // deflate
        o.extend_from_slice(&self.time.to_le_bytes());
        o.extend_from_slice(&self.date.to_le_bytes());
        o.extend_from_slice(&crc.to_le_bytes());
        o.extend_from_slice(&csize.to_le_bytes());
        o.extend_from_slice(&usize_.to_le_bytes());
        o.extend_from_slice(&name_len.to_le_bytes());
        o.extend_from_slice(&0u16.to_le_bytes()); // extra
        o.extend_from_slice(name.as_bytes());
        o.extend_from_slice(&packed);

        // Its entry in the central directory.
        let c = &mut self.central;
        c.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        c.extend_from_slice(&20u16.to_le_bytes()); // made by: 2.0, MS-DOS
        c.extend_from_slice(&20u16.to_le_bytes()); // version needed
        c.extend_from_slice(&0u16.to_le_bytes()); // flags
        c.extend_from_slice(&8u16.to_le_bytes()); // deflate
        c.extend_from_slice(&self.time.to_le_bytes());
        c.extend_from_slice(&self.date.to_le_bytes());
        c.extend_from_slice(&crc.to_le_bytes());
        c.extend_from_slice(&csize.to_le_bytes());
        c.extend_from_slice(&usize_.to_le_bytes());
        c.extend_from_slice(&name_len.to_le_bytes());
        c.extend_from_slice(&0u16.to_le_bytes()); // extra
        c.extend_from_slice(&0u16.to_le_bytes()); // comment
        c.extend_from_slice(&0u16.to_le_bytes()); // disk
        c.extend_from_slice(&0u16.to_le_bytes()); // internal attributes
        c.extend_from_slice(&0u32.to_le_bytes()); // external attributes
        c.extend_from_slice(&offset.to_le_bytes());
        c.extend_from_slice(name.as_bytes());
        self.count += 1;
    }

    fn finish(mut self) -> Vec<u8> {
        let cd_offset = self.out.len() as u32;
        let cd_size = self.central.len() as u32;
        self.out.extend_from_slice(&self.central);
        let o = &mut self.out;
        o.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        o.extend_from_slice(&0u16.to_le_bytes()); // this disk
        o.extend_from_slice(&0u16.to_le_bytes()); // disk with the directory
        o.extend_from_slice(&self.count.to_le_bytes());
        o.extend_from_slice(&self.count.to_le_bytes());
        o.extend_from_slice(&cd_size.to_le_bytes());
        o.extend_from_slice(&cd_offset.to_le_bytes());
        o.extend_from_slice(&0u16.to_le_bytes()); // comment
        self.out
    }
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    #[test]
    fn escapes_markup_and_drops_control_characters() {
        assert_eq!(
            esc("a<b>&\"c'\u{1}\u{7}d\te"),
            "a&lt;b&gt;&amp;&quot;c&apos;d\te"
        );
    }

    #[test]
    fn line_breaks_become_breaks() {
        let r = run("one\r\ntwo\nthree", Look::default());
        assert_eq!(r.matches("<w:br/>").count(), 2);
        assert!(!r.contains('\r'));
    }

    #[test]
    fn dos_time_packs_the_fields() {
        let dt = date(2026, 12, 11).at(14, 5, 31, 0);
        let (time, d) = dos_time(dt);
        assert_eq!(d >> 9, 46);
        assert_eq!((d >> 5) & 0xf, 12);
        assert_eq!(d & 0x1f, 11);
        assert_eq!(time >> 11, 14);
        assert_eq!((time >> 5) & 0x3f, 5);
        assert_eq!(time & 0x1f, 15);
    }
}
