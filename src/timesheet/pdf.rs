//! The timesheet and reports as PDF: A4 portrait, 2 cm margins, Noto Sans
//! (embedded, cut down to the glyphs the file uses), "Side X av Y" at the
//! foot of each page.
//!
//! The work is in two steps. [`layout_timesheet`] and [`layout_report`] turn
//! the model into lines ([`PdfLine`]: a title, a heading, a line of text or a
//! table row) and break them into pages ([`PdfPage`]) with the rules of the
//! Word file: a heading stays with what follows, a table's head row is
//! repeated on each page, a day's rows stay with the day's sum, and a week's
//! sums never stand alone at the top of a page. [`render`] then writes the
//! pages.
//!
//! The timesheet PDF has the same text, in the same order, as the Word file:
//! both take their lines from the same helpers in the parent module
//! (`head_lines`, `day_lines`, `sum_lines`, `project_lines`, …), and a test
//! compares the two files text by text.
//!
//! The PDF is written with `pdf-writer` (a CID font with Identity-H encoding
//! and a ToUnicode map, so text can be searched and copied); `skrifa`
//! reads the fonts' character maps and advances, and `subsetter` cuts them
//! down. Characters the fonts do not have (emoji, for example) are drawn as
//! `?`.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::sync::OnceLock;

use pdf_writer::types::{CidFontType, FontFlags, SystemInfo, UnicodeCmap};
use pdf_writer::{Content, Filter, Finish as _, Name, Pdf, Rect, Ref, Str, TextStr};
use skrifa::charmap::Charmap;
use skrifa::instance::{LocationRef, Size};
use skrifa::metrics::{GlyphMetrics, Metrics};
use skrifa::{FontRef, GlyphId, MetadataProvider as _};
use subsetter::GlyphRemapper;
use vole_kit::i18n::{self, Lang};

use super::{
    Timesheet, day_lines, draft_lines, head_lines, project_lines, sum_lines, target_days, tx,
    vacation_line, week_title,
};
use crate::period;
use crate::reports::{self, Report};

// ---------------------------------------------------------------------------
// Lines and pages
// ---------------------------------------------------------------------------

/// What a line is; it decides the size, the weight and the spacing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    /// "Timeliste": 16 pt, bold.
    Title,
    /// A week, "Sum for perioden", …: 12 pt, bold, kept with what follows.
    Heading,
    /// A line of text, 10 pt.
    Text,
    /// A footnote, 8 pt.
    Small,
    /// The signature line, with room above it.
    Signature,
    /// A table's head row: bold, shaded, repeated on each page.
    Head,
    /// A table row.
    Row,
    /// A table's sum row: bold.
    Sum,
    /// A little room between two tables (ends a table).
    Gap,
}

impl LineKind {
    fn is_table(self) -> bool {
        matches!(self, LineKind::Head | LineKind::Row | LineKind::Sum)
    }
}

/// The columns of a table (as in the Word file), or one cell across the
/// page for text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Columns {
    /// One cell, the width of the text.
    Full,
    /// Dato | Aktivitet | Fra | Til | Pause | Timer | Merknad.
    Week,
    /// The sums under a week and for the period: label | hours.
    Sums,
    /// Prosjekt | Timer | Teller mot ukemålet.
    Projects,
    /// A report: label | hours | counted hours.
    Report,
}

impl Columns {
    /// Widths in twentieths of a point of the Word file's 9638-wide text;
    /// scaled to the page here.
    fn twips(self) -> &'static [u32] {
        match self {
            Columns::Full => &[9638],
            Columns::Week => &[1157, 2120, 771, 964, 771, 771, 3084],
            Columns::Sums => &[3855, 1542],
            Columns::Projects => &[4819, 1542, 3277],
            Columns::Report => &[5782, 1928, 1928],
        }
    }

    /// The cell widths in points.
    fn widths(self) -> Vec<f32> {
        self.twips()
            .iter()
            .map(|t| *t as f32 / 9638.0 * TEXT_W)
            .collect()
    }

    /// Numbers stand to the right.
    fn right(self, i: usize) -> bool {
        match self {
            Columns::Full => false,
            Columns::Week => i == 5,
            Columns::Sums | Columns::Projects => i == 1,
            Columns::Report => i >= 1,
        }
    }
}

/// One line of a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdfLine {
    /// The cells; text lines have one.
    pub cells: Vec<String>,
    pub bold: bool,
    /// The draft warnings are red.
    pub red: bool,
    pub kind: LineKind,
    pub columns: Columns,
    /// Kept on the same page as the next line.
    pub keep_with_next: bool,
    /// A table head repeated at the top of a page (not in the model).
    pub repeated: bool,
    /// Where the marks start in the last cell (a byte index): a cell too
    /// tall for a page is shortened in its description only, never in its
    /// marks.
    pub marks_at: Option<usize>,
}

impl PdfLine {
    fn text(kind: LineKind, text: impl Into<String>) -> PdfLine {
        PdfLine {
            cells: vec![text.into()],
            bold: matches!(kind, LineKind::Title | LineKind::Heading),
            red: false,
            kind,
            columns: Columns::Full,
            keep_with_next: kind == LineKind::Heading,
            repeated: false,
            marks_at: None,
        }
    }

    fn row(kind: LineKind, columns: Columns, cells: Vec<String>) -> PdfLine {
        PdfLine {
            cells,
            bold: matches!(kind, LineKind::Head | LineKind::Sum),
            red: false,
            kind,
            columns,
            keep_with_next: false,
            repeated: false,
            marks_at: None,
        }
    }

    fn gap(keep_with_next: bool) -> PdfLine {
        PdfLine {
            cells: Vec::new(),
            bold: false,
            red: false,
            kind: LineKind::Gap,
            columns: Columns::Full,
            keep_with_next,
            repeated: false,
            marks_at: None,
        }
    }

    fn draft(text: impl Into<String>) -> PdfLine {
        PdfLine {
            bold: true,
            red: true,
            ..PdfLine::text(LineKind::Text, text)
        }
    }
}

/// One page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdfPage {
    pub lines: Vec<PdfLine>,
}

/// What the file says about itself: its title (the document properties)
/// and the language of the page numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocInfo {
    pub title: String,
    pub lang: Lang,
}

// ---------------------------------------------------------------------------
// The timesheet and reports as lines
// ---------------------------------------------------------------------------

/// The sums table under a week or for the period: label | hours, the sum
/// and the deviation bold, all kept together.
fn sums_lines(out: &mut Vec<PdfLine>, lines: Vec<super::SumLine>) {
    let n = lines.len();
    for (i, l) in lines.into_iter().enumerate() {
        let kind = if l.strong {
            LineKind::Sum
        } else {
            LineKind::Row
        };
        let mut line = PdfLine::row(kind, Columns::Sums, vec![l.label, l.value]);
        line.keep_with_next = i + 1 < n;
        out.push(line);
    }
}

/// The timesheet as lines, in the order of the Word file.
pub fn timesheet_lines(ts: &Timesheet) -> Vec<PdfLine> {
    let nb = Lang::NB;
    let mut out = vec![PdfLine::text(LineKind::Title, tx(nb, "sheet.title"))];
    for line in head_lines(ts) {
        out.push(PdfLine::text(LineKind::Text, line));
    }
    for line in draft_lines(ts) {
        out.push(PdfLine::draft(line));
    }
    let week_head = || {
        let mut head = PdfLine::row(
            LineKind::Head,
            Columns::Week,
            [
                "sheet.col_date",
                "sheet.col_activity",
                "sheet.col_from",
                "sheet.col_to",
                "sheet.col_break",
                "sheet.col_hours",
                "sheet.col_note",
            ]
            .iter()
            .map(|k| tx(nb, k).to_string())
            .collect(),
        );
        head.keep_with_next = true;
        head
    };
    for w in &ts.weeks {
        out.push(PdfLine::text(LineKind::Heading, week_title(nb, w)));
        out.push(week_head());
        let days: Vec<_> = w.days.iter().flat_map(day_lines).collect();
        let n = days.len();
        for (i, d) in days.into_iter().enumerate() {
            let kind = if d.sum { LineKind::Sum } else { LineKind::Row };
            let mut line = PdfLine::row(kind, Columns::Week, d.cells.to_vec());
            line.marks_at = d.marks_at;
            // A day's rows stay with its sum; the last line of the week
            // stays with the week's sums.
            line.keep_with_next = !d.sum || i + 1 == n;
            out.push(line);
        }
        out.push(PdfLine::gap(true));
        sums_lines(&mut out, sum_lines(nb, &w.totals, Some(target_days(w))));
        out.push(PdfLine::gap(false));
    }

    out.push(PdfLine::text(
        LineKind::Heading,
        tx(nb, "sheet.period_title"),
    ));
    sums_lines(&mut out, sum_lines(nb, &ts.totals, None));
    out.push(PdfLine::gap(false));

    out.push(PdfLine::text(
        LineKind::Heading,
        tx(nb, "sheet.projects_title"),
    ));
    let mut head = PdfLine::row(
        LineKind::Head,
        Columns::Projects,
        ["sheet.col_project", "sheet.col_hours", "sheet.col_counts"]
            .iter()
            .map(|k| tx(nb, k).to_string())
            .collect(),
    );
    head.keep_with_next = true;
    out.push(head);
    for (cells, sum) in project_lines(ts) {
        let kind = if sum { LineKind::Sum } else { LineKind::Row };
        let mut line = PdfLine::row(kind, Columns::Projects, cells.to_vec());
        line.keep_with_next = !sum;
        out.push(line);
    }
    out.push(PdfLine::gap(false));

    for v in &ts.vacation {
        if let Some(line) = vacation_line(nb, v, &period::fmt_date_nb(v.as_of)) {
            out.push(PdfLine::text(LineKind::Text, line));
        }
    }
    out.push(PdfLine::text(LineKind::Small, tx(nb, "sheet.footnote")));
    out.extend(pdf_notes(nb, &out));
    if ts.signature {
        out.push(PdfLine::text(
            LineKind::Signature,
            tx(nb, "sheet.signature"),
        ));
    }
    out
}

/// The timesheet laid out on pages.
pub fn layout_timesheet(ts: &Timesheet) -> Vec<PdfPage> {
    paginate(timesheet_lines(ts))
}

/// A report as lines: the title, what it covers, the draft warnings, the
/// table with its sum, and the notes.
pub fn report_lines(r: &Report) -> Vec<PdfLine> {
    let mut out = vec![PdfLine::text(LineKind::Title, r.title.clone())];
    for line in reports::head_lines(r) {
        out.push(PdfLine::text(LineKind::Text, line));
    }
    for line in reports::draft_lines(r) {
        out.push(PdfLine::draft(line));
    }
    // As in the Word file: a little room above the table.
    out.push(PdfLine::gap(false));
    let table = reports::table_lines(r);
    let n = table.len();
    for (i, (cells, kind)) in table.into_iter().enumerate() {
        let kind = match kind {
            reports::TableLine::Head => LineKind::Head,
            reports::TableLine::Row => LineKind::Row,
            reports::TableLine::Sum => LineKind::Sum,
        };
        let mut line = PdfLine::row(kind, Columns::Report, cells.to_vec());
        // The head stays with the first row, the last row with the sum.
        line.keep_with_next = kind == LineKind::Head || i + 2 == n;
        out.push(line);
    }
    out.push(PdfLine::gap(false));
    for note in reports::notes(r) {
        out.push(PdfLine::text(LineKind::Small, note));
    }
    out.extend(pdf_notes(r.lang, &out));
    out
}

/// The notes only the PDF needs: that a long note was shortened (the Word
/// file has it in full), and what a character the fonts lack looks like.
fn pdf_notes(lang: Lang, lines: &[PdfLine]) -> Vec<PdfLine> {
    let (mut cut, mut replaced) = (false, false);
    for line in lines {
        let cells = layout_cells(line);
        cut |= cells.cut;
        replaced |= cells.replaced;
    }
    let mut out = Vec::new();
    if cut {
        out.push(PdfLine::text(
            LineKind::Small,
            i18n::t_in(lang, "sheet.pdf_shortened"),
        ));
    }
    if replaced {
        out.push(PdfLine::text(
            LineKind::Small,
            i18n::interpolate(
                i18n::t_in(lang, "sheet.pdf_placeholder"),
                &[("sign", &placeholder().to_string())],
            ),
        ));
    }
    out
}

/// A report laid out on pages.
pub fn layout_report(r: &Report) -> Vec<PdfPage> {
    paginate(report_lines(r))
}

// ---------------------------------------------------------------------------
// Measures
// ---------------------------------------------------------------------------

/// A4 portrait in points, 2 cm margins.
const PAGE_W: f32 = 595.276;
const PAGE_H: f32 = 841.89;
const MARGIN: f32 = 56.693;
const TEXT_W: f32 = PAGE_W - 2.0 * MARGIN;
const TOP: f32 = PAGE_H - MARGIN;
const BOTTOM: f32 = MARGIN;
/// Room inside a table cell.
const PAD_X: f32 = 3.0;
const PAD_Y: f32 = 2.0;

fn font_size(kind: LineKind) -> f32 {
    match kind {
        LineKind::Title => 16.0,
        LineKind::Heading => 12.0,
        LineKind::Text | LineKind::Signature => 10.0,
        LineKind::Small => 8.0,
        LineKind::Head | LineKind::Row | LineKind::Sum => 8.5,
        LineKind::Gap => 0.0,
    }
}

fn leading(size: f32) -> f32 {
    size * 1.3
}

/// Space above and below a line.
fn spacing(line: &PdfLine) -> (f32, f32) {
    match line.kind {
        LineKind::Title => (0.0, 6.0),
        LineKind::Heading => (12.0, 4.0),
        LineKind::Text if line.red => (4.0, 2.0),
        LineKind::Text => (0.0, 2.0),
        LineKind::Small => (6.0, 0.0),
        LineKind::Signature => (36.0, 0.0),
        LineKind::Gap => (0.0, 6.0),
        LineKind::Head | LineKind::Row | LineKind::Sum => (0.0, 0.0),
    }
}

/// Which font a line uses: 0 regular, 1 bold.
fn font_of(line: &PdfLine) -> usize {
    usize::from(line.bold)
}

/// The most lines a cell may have, so that its line fits on an empty page.
fn max_lines(line: &PdfLine) -> usize {
    let (before, after) = spacing(line);
    let pad = if line.kind.is_table() {
        2.0 * PAD_Y
    } else {
        0.0
    };
    let room = TOP - BOTTOM - before - after - pad;
    ((room / leading(font_size(line.kind))).floor() as usize).max(1)
}

/// The cells of a line as drawn.
struct Cells {
    /// Each cell broken into the lines that fit its width.
    lines: Vec<Vec<String>>,
    /// A cell was too tall for a page and was shortened.
    cut: bool,
    /// A character the font lacks was replaced by [`placeholder`].
    replaced: bool,
}

/// Shortens `lines` to `max` with `…` at the end.
fn shorten(mut lines: Vec<String>, max: usize) -> Vec<String> {
    if lines.len() > max {
        lines.truncate(max.max(1));
        if let Some(last) = lines.last_mut() {
            last.push('\u{2026}');
        }
    }
    lines
}

/// The cells of a line, wrapped to their widths. A cell that would not fit
/// on a page is shortened: a note in its description only (its marks are
/// always shown), any other cell at its end.
fn layout_cells(line: &PdfLine) -> Cells {
    let font = font_of(line);
    let size = font_size(line.kind);
    let max = max_lines(line);
    let last = line.cells.len().saturating_sub(1);
    let (mut cut, mut replaced) = (false, false);
    let lines = line
        .cells
        .iter()
        .zip(line.columns.widths())
        .enumerate()
        .map(|(i, (text, w))| {
            let inner = if line.kind.is_table() {
                w - 2.0 * PAD_X
            } else {
                w
            };
            let mut wrapped = |t: &str| {
                let (t, r) = printable(font, t);
                replaced |= r;
                wrap_text(font, size, &t, inner)
            };
            let all = wrapped(text);
            if all.len() <= max {
                return all;
            }
            let split = line
                .marks_at
                .filter(|k| i == last && *k <= text.len() && text.is_char_boundary(*k));
            let out = match split {
                Some(k) => {
                    let marks = shorten(wrapped(&text[k..]), max);
                    let room = max.saturating_sub(marks.len()).max(1);
                    let mut out = if k == 0 {
                        Vec::new()
                    } else {
                        shorten(wrapped(text[..k].trim_end()), room)
                    };
                    out.extend(marks);
                    out
                }
                None => shorten(all, max),
            };
            cut |= out.iter().any(|l| l.ends_with('\u{2026}'));
            out
        })
        .collect();
    Cells {
        lines,
        cut,
        replaced,
    }
}

/// The text of every cell as the PDF draws it, page by page and line by
/// line (without the repeated table heads and the page numbers): the lines
/// of a cell joined by line breaks; empty cells left out.
pub fn drawn_text(pages: &[PdfPage]) -> Vec<String> {
    pages
        .iter()
        .flat_map(|p| &p.lines)
        .filter(|l| !l.repeated)
        .flat_map(|l| layout_cells(l).lines)
        .map(|lines| lines.join("\n"))
        .filter(|t| !t.is_empty())
        .collect()
}

/// `text` as the PDF draws it with the regular (`bold = false`) or bold
/// font: without control characters, and with [`placeholder`] for each
/// character the font lacks.
pub fn printable_text(text: &str, bold: bool) -> String {
    printable(usize::from(bold), text).0
}

/// The sign drawn for a character the fonts lack (an emoji, for example).
pub fn placeholder() -> char {
    static SIGN: OnceLock<char> = OnceLock::new();
    *SIGN.get_or_init(|| {
        ['\u{25a1}', '\u{fffd}', '\u{2610}']
            .into_iter()
            .find(|c| fonts().iter().all(|f| f.charmap.map(*c).is_some()))
            .unwrap_or('?')
    })
}

/// [`clean`] text with [`placeholder`] for what the font lacks; whether it
/// replaced anything.
fn printable(font: usize, text: &str) -> (String, bool) {
    let f = &fonts()[font];
    let mut replaced = false;
    let out = clean(text)
        .chars()
        .map(|c| {
            if c == '\n' || f.charmap.map(c).is_some() {
                c
            } else {
                replaced = true;
                placeholder()
            }
        })
        .collect();
    (out, replaced)
}

/// The height of a line on the page, with its spacing.
fn height(line: &PdfLine) -> f32 {
    let (before, after) = spacing(line);
    if line.kind == LineKind::Gap {
        return before + after;
    }
    let size = font_size(line.kind);
    let rows = layout_cells(line)
        .lines
        .iter()
        .map(Vec::len)
        .max()
        .unwrap_or(1)
        .max(1);
    let body = rows as f32 * leading(size);
    let pad = if line.kind.is_table() {
        2.0 * PAD_Y
    } else {
        0.0
    };
    before + body + pad + after
}

/// Text without characters a page can not show: control characters go, a
/// tab is a space. Line breaks stay.
fn clean(s: &str) -> String {
    let s = s.replace("\r\n", "\n").replace('\r', "\n");
    s.chars()
        .filter_map(|c| match c {
            '\n' => Some('\n'),
            '\t' => Some(' '),
            c if c.is_control() => None,
            '\u{feff}' | '\u{200b}' => None,
            c => Some(c),
        })
        .collect()
}

/// Breaks `text` into lines no wider than `width`: at spaces (a no-break
/// space keeps its words together), and inside a word that is wider than a
/// line. A line break in the text starts a new line.
fn wrap_text(font: usize, size: f32, text: &str, width: f32) -> Vec<String> {
    let mut out = Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        for word in para.split(' ').filter(|w| !w.is_empty()) {
            let candidate = if line.is_empty() {
                word.to_string()
            } else {
                format!("{line} {word}")
            };
            if text_width(font, size, &candidate) <= width {
                line = candidate;
                continue;
            }
            if !line.is_empty() {
                out.push(std::mem::take(&mut line));
            }
            // A word wider than the line is cut where it no longer fits.
            for c in word.chars() {
                line.push(c);
                if text_width(font, size, &line) > width && line.chars().count() > 1 {
                    line.pop();
                    out.push(std::mem::take(&mut line));
                    line.push(c);
                }
            }
        }
        out.push(line);
    }
    out
}

// ---------------------------------------------------------------------------
// Pages
// ---------------------------------------------------------------------------

/// Breaks the lines into pages. Lines chained by `keep_with_next` move to
/// the next page together when they do not fit (unless the chain is longer
/// than a page; then it breaks where it must). A table that goes on to a new
/// page gets its head row again there.
pub fn paginate(lines: Vec<PdfLine>) -> Vec<PdfPage> {
    let room = TOP - BOTTOM;
    let mut pages: Vec<PdfPage> = Vec::new();
    let mut page: Vec<PdfLine> = Vec::new();
    let mut used = 0.0f32;
    let mut head: Option<PdfLine> = None;

    let new_page = |pages: &mut Vec<PdfPage>,
                    page: &mut Vec<PdfLine>,
                    used: &mut f32,
                    head: &Option<PdfLine>,
                    next: &PdfLine| {
        pages.push(PdfPage {
            lines: std::mem::take(page),
        });
        *used = 0.0;
        if let Some(h) = head
            && matches!(next.kind, LineKind::Row | LineKind::Sum)
            && next.columns == h.columns
        {
            let mut again = h.clone();
            again.repeated = true;
            *used += height(&again);
            page.push(again);
        }
    };

    let mut i = 0;
    while i < lines.len() {
        let mut j = i;
        while j + 1 < lines.len() && lines[j].keep_with_next {
            j += 1;
        }
        let block = &lines[i..=j];
        let block_h: f32 = block.iter().map(height).sum();
        let head_h = head.as_ref().map_or(0.0, height);
        if !page.is_empty() && used + block_h > room && block_h + head_h <= room {
            new_page(&mut pages, &mut page, &mut used, &head, &block[0]);
        }
        for line in block {
            let h = height(line);
            if !page.is_empty() && used + h > room {
                new_page(&mut pages, &mut page, &mut used, &head, line);
            }
            match line.kind {
                LineKind::Head => head = Some(line.clone()),
                LineKind::Row | LineKind::Sum => {
                    if head.as_ref().is_some_and(|h| h.columns != line.columns) {
                        head = None;
                    }
                }
                _ => head = None,
            }
            used += h;
            page.push(line.clone());
        }
        i = j + 1;
    }
    if !page.is_empty() || pages.is_empty() {
        pages.push(PdfPage { lines: page });
    }
    pages
}

// ---------------------------------------------------------------------------
// Fonts
// ---------------------------------------------------------------------------

static REGULAR: &[u8] = include_bytes!("../../assets/fonts/NotoSans-Regular.ttf");
static BOLD: &[u8] = include_bytes!("../../assets/fonts/NotoSans-Bold.ttf");

struct Font {
    data: &'static [u8],
    charmap: Charmap<'static>,
    glyphs: GlyphMetrics<'static>,
    metrics: Metrics,
    /// The PDF name of the font.
    base: &'static str,
}

fn fonts() -> &'static [Font; 2] {
    static FONTS: OnceLock<[Font; 2]> = OnceLock::new();
    FONTS.get_or_init(|| {
        let load = |data: &'static [u8], base| {
            let font = FontRef::new(data).expect("the embedded Noto Sans fonts parse");
            Font {
                data,
                charmap: font.charmap(),
                glyphs: font.glyph_metrics(Size::unscaled(), LocationRef::default()),
                metrics: font.metrics(Size::unscaled(), LocationRef::default()),
                base,
            }
        };
        [
            load(REGULAR, "NotoSans-Regular"),
            load(BOLD, "NotoSans-Bold"),
        ]
    })
}

/// The glyph of `c`, or of `?` when the font does not have it; and the
/// character the glyph stands for. The fonts have fewer than 65 536 glyphs.
fn glyph(font: &Font, c: char) -> (u16, char) {
    let id = |g: GlyphId| u16::try_from(g.to_u32()).unwrap_or(0);
    match font.charmap.map(c) {
        Some(g) => (id(g), c),
        None => (font.charmap.map('?').map_or(0, id), '?'),
    }
}

/// The advance of a glyph in thousandths of the font size.
fn advance(font: &Font, g: u16) -> f32 {
    let units = f32::from(font.metrics.units_per_em);
    font.glyphs
        .advance_width(GlyphId::new(u32::from(g)))
        .unwrap_or(0.0)
        * 1000.0
        / units
}

/// The width of `text` in points.
fn text_width(font: usize, size: f32, text: &str) -> f32 {
    let f = &fonts()[font];
    text.chars().map(|c| advance(f, glyph(f, c).0)).sum::<f32>() * size / 1000.0
}

/// The glyphs a file uses, per font, and what they stand for.
struct Glyphs {
    remap: [GlyphRemapper; 2],
    unicode: [BTreeMap<u16, char>; 2],
}

impl Glyphs {
    fn new() -> Self {
        Glyphs {
            remap: [GlyphRemapper::new(), GlyphRemapper::new()],
            unicode: [BTreeMap::new(), BTreeMap::new()],
        }
    }

    /// `text` as the 2-byte glyph ids of the cut-down font.
    fn encode(&mut self, font: usize, text: &str) -> Vec<u8> {
        let f = &fonts()[font];
        let mut out = Vec::with_capacity(text.len() * 2);
        for c in text.chars() {
            let (g, shown) = glyph(f, c);
            let id = self.remap[font].remap(g);
            self.unicode[font].entry(id).or_insert(shown);
            out.extend_from_slice(&id.to_be_bytes());
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

const FONT_NAMES: [&[u8]; 2] = [b"F1", b"F2"];

/// Draws `text` with its left end at `x` on the baseline `y`.
fn show(
    content: &mut Content,
    glyphs: &mut Glyphs,
    font: usize,
    size: f32,
    x: f32,
    y: f32,
    text: &str,
) {
    if text.is_empty() {
        return;
    }
    let bytes = glyphs.encode(font, text);
    content
        .begin_text()
        .set_font(Name(FONT_NAMES[font]), size)
        .next_line(x, y)
        .show(Str(&bytes))
        .end_text();
}

/// Draws one line with its top at `top`; returns the top of the next.
fn draw_line(content: &mut Content, glyphs: &mut Glyphs, line: &PdfLine, top: f32) -> f32 {
    let h = height(line);
    if line.kind == LineKind::Gap {
        return top - h;
    }
    let (before, _) = spacing(line);
    let size = font_size(line.kind);
    let lead = leading(size);
    let font = font_of(line);
    let cells = layout_cells(line).lines;
    let rows = cells.iter().map(Vec::len).max().unwrap_or(1).max(1);
    let table = line.kind.is_table();
    let box_top = top - before;
    let box_h = rows as f32 * lead + if table { 2.0 * PAD_Y } else { 0.0 };

    let widths = line.columns.widths();
    if table {
        let mut x = MARGIN;
        content.save_state();
        content.set_line_width(0.5).set_stroke_gray(0.65);
        if line.kind == LineKind::Head {
            content.set_fill_gray(0.93);
        }
        for w in &widths {
            content.rect(x, box_top - box_h, *w, box_h);
            if line.kind == LineKind::Head {
                content.fill_nonzero_and_stroke();
            } else {
                content.stroke();
            }
            x += w;
        }
        content.restore_state();
    }

    if line.red {
        content.set_fill_rgb(0.75, 0.0, 0.0);
    } else {
        content.set_fill_gray(0.0);
    }
    let mut x = MARGIN;
    for (i, (texts, w)) in cells.iter().zip(&widths).enumerate() {
        let pad_x = if table { PAD_X } else { 0.0 };
        let mut baseline = box_top - if table { PAD_Y } else { 0.0 } - size * 1.0;
        for t in texts {
            let left = if line.columns.right(i) {
                x + w - pad_x - text_width(font, size, t)
            } else {
                x + pad_x
            };
            show(content, glyphs, font, size, left, baseline, t);
            baseline -= lead;
        }
        x += w;
    }
    top - h
}

/// Squeezes `data` for a FlateDecode stream (zlib).
fn deflate(data: &[u8]) -> Vec<u8> {
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(data).expect("writing to memory");
    enc.finish().expect("writing to memory")
}

/// The PDF file of `pages`.
pub fn render(pages: &[PdfPage], info: &DocInfo) -> Vec<u8> {
    let mut glyphs = Glyphs::new();
    let page_of = i18n::t_in(info.lang, "sheet.page_of");
    let count = pages.len().max(1);

    // The page contents first: they decide which glyphs the fonts keep.
    let mut streams = Vec::with_capacity(count);
    for (n, page) in pages.iter().enumerate() {
        let mut content = Content::new();
        let mut top = TOP;
        for line in &page.lines {
            top = draw_line(&mut content, &mut glyphs, line, top);
        }
        let foot = i18n::interpolate(
            page_of,
            &[
                ("page", &(n + 1).to_string()),
                ("pages", &count.to_string()),
            ],
        );
        let size = 8.0;
        let x = (PAGE_W - text_width(0, size, &foot)) / 2.0;
        content.set_fill_gray(0.0);
        show(&mut content, &mut glyphs, 0, size, x, BOTTOM / 2.0, &foot);
        streams.push(deflate(&content.finish()));
    }
    if streams.is_empty() {
        streams.push(deflate(&Content::new().finish()));
    }

    let mut next = 1;
    let mut alloc = || {
        let r = Ref::new(next);
        next += 1;
        r
    };
    let catalog = alloc();
    let tree = alloc();
    let info_id = alloc();
    let page_ids: Vec<(Ref, Ref)> = streams.iter().map(|_| (alloc(), alloc())).collect();
    let font_ids: Vec<[Ref; 5]> = (0..2)
        .map(|_| [alloc(), alloc(), alloc(), alloc(), alloc()])
        .collect();

    let mut pdf = Pdf::new();
    pdf.catalog(catalog)
        .pages(tree)
        .lang(TextStr(if info.lang == Lang::NB { "nb-NO" } else { "en" }));
    pdf.pages(tree)
        .kids(page_ids.iter().map(|(p, _)| *p))
        .count(i32::try_from(page_ids.len()).unwrap_or(i32::MAX));
    pdf.document_info(info_id)
        .title(TextStr(&info.title))
        .producer(TextStr(crate::product::NAME));

    for ((page_id, content_id), data) in page_ids.iter().zip(&streams) {
        let mut page = pdf.page(*page_id);
        page.parent(tree)
            .media_box(Rect::new(0.0, 0.0, PAGE_W, PAGE_H))
            .contents(*content_id);
        let mut res = page.resources();
        let mut fonts_dict = res.fonts();
        for (i, ids) in font_ids.iter().enumerate() {
            fonts_dict.pair(Name(FONT_NAMES[i]), ids[0]);
        }
        fonts_dict.finish();
        res.finish();
        page.finish();
        pdf.stream(*content_id, data).filter(Filter::FlateDecode);
    }

    for (i, ids) in font_ids.iter().enumerate() {
        write_font(
            &mut pdf,
            &fonts()[i],
            &glyphs.remap[i],
            &glyphs.unicode[i],
            *ids,
        );
    }
    pdf.finish()
}

/// One embedded font: the Type 0 font, its CID font, the descriptor, the
/// cut-down font file and the map back to Unicode.
fn write_font(
    pdf: &mut Pdf,
    font: &Font,
    remap: &GlyphRemapper,
    unicode: &BTreeMap<u16, char>,
    [type0, cid, descriptor, file, to_unicode]: [Ref; 5],
) {
    let system = SystemInfo {
        registry: Str(b"Adobe"),
        ordering: Str(b"Identity"),
        supplement: 0,
    };
    // A subset gets a six-letter tag in front of its name.
    let tag = if font.base.ends_with("Bold") {
        "PUFFBD"
    } else {
        "PUFFRG"
    };
    let name = format!("{tag}+{}", font.base);
    let scale = 1000.0 / f32::from(font.metrics.units_per_em);
    let widths: Vec<f32> = remap
        .remapped_gids()
        .map(|old| advance(font, old))
        .collect();

    pdf.type0_font(type0)
        .base_font(Name(name.as_bytes()))
        .encoding_predefined(Name(b"Identity-H"))
        .descendant_font(cid)
        .to_unicode(to_unicode);
    pdf.cid_font(cid)
        .subtype(CidFontType::Type2)
        .base_font(Name(name.as_bytes()))
        .system_info(system)
        .font_descriptor(descriptor)
        .default_width(0.0)
        .cid_to_gid_map_predefined(Name(b"Identity"))
        .widths()
        .consecutive(0, widths);

    let m = &font.metrics;
    let s = |v: f32| v * scale;
    let bbox = m
        .bounds
        .map_or(Rect::new(0.0, s(m.descent), 1000.0, s(m.ascent)), |b| {
            Rect::new(s(b.x_min), s(b.y_min), s(b.x_max), s(b.y_max))
        });
    pdf.font_descriptor(descriptor)
        .name(Name(name.as_bytes()))
        .flags(FontFlags::NON_SYMBOLIC)
        .bbox(bbox)
        .italic_angle(0.0)
        .ascent(s(m.ascent))
        .descent(s(m.descent))
        .cap_height(s(m.cap_height.unwrap_or(m.ascent)))
        .stem_v(if font.base.ends_with("Bold") {
            140.0
        } else {
            80.0
        })
        .font_file2(file);

    let data = subsetter::subset(font.data, 0, remap).expect("the embedded fonts can be cut down");
    let packed = deflate(&data);
    pdf.stream(file, &packed).filter(Filter::FlateDecode).pair(
        Name(b"Length1"),
        i32::try_from(data.len()).unwrap_or(i32::MAX),
    );

    let mut cmap = UnicodeCmap::new(Name(b"Puffin-UCS"), system);
    for (id, c) in unicode {
        cmap.pair(*id, *c);
    }
    let cmap = cmap.finish();
    pdf.cmap(to_unicode, &cmap);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_wraps_at_spaces_and_inside_long_words() {
        let lines = wrap_text(0, 10.0, "one two three", 1000.0);
        assert_eq!(lines, vec!["one two three"]);
        let narrow = wrap_text(0, 10.0, "one two three", 40.0);
        assert!(narrow.len() >= 2, "{narrow:?}");
        assert!(
            narrow
                .iter()
                .all(|l| text_width(0, 10.0, l) <= 40.0 || l.chars().count() == 1)
        );
        let long = wrap_text(0, 10.0, &"x".repeat(200), 50.0);
        assert!(long.len() > 3);
        assert_eq!(long.concat(), "x".repeat(200));
        // A no-break space holds its words together.
        assert_eq!(wrap_text(0, 8.5, "02:00\u{a0}(+1)", 1000.0).len(), 1);
        // A line break in the text is kept.
        assert_eq!(wrap_text(0, 10.0, "a\nb", 1000.0), vec!["a", "b"]);
    }

    #[test]
    fn the_til_column_holds_a_time_on_the_next_day() {
        let w = Columns::Week.widths()[3] - 2.0 * PAD_X;
        assert!(text_width(0, 8.5, "02:00\u{a0}(+1)") <= w);
    }

    #[test]
    fn missing_characters_become_question_marks() {
        let f = &fonts()[0];
        assert_eq!(glyph(f, '\u{1f600}').1, '?');
        assert_eq!(glyph(f, 'Ø').1, 'Ø');
        assert_eq!(glyph(f, '\u{2212}').1, '\u{2212}');
        assert_eq!(clean("a\u{1}\tb\r\nc\u{feff}"), "a b\nc");
    }

    #[test]
    fn no_line_is_taller_than_a_page() {
        let names = "Navn Navnesen, ".repeat(2000);
        for line in [
            PdfLine::text(LineKind::Text, names.clone()),
            PdfLine::row(
                LineKind::Row,
                Columns::Report,
                vec![names.clone(), "1,00".into(), "1,00".into()],
            ),
        ] {
            assert!(height(&line) <= TOP - BOTTOM, "{:?}", line.kind);
            let cells = layout_cells(&line);
            assert!(cells.cut);
            assert!(cells.lines[0].last().unwrap().ends_with('\u{2026}'));
        }
        // The marks of a note are never cut.
        let mut row = PdfLine::row(
            LineKind::Row,
            Columns::Week,
            vec![String::new(); 6]
                .into_iter()
                .chain([format!("{}. Må sjekkes", "x\n".repeat(400).trim_end())])
                .collect(),
        );
        row.marks_at = Some("x\n".repeat(400).trim_end().len() + 2);
        let cells = layout_cells(&row);
        assert!(cells.cut);
        assert_eq!(cells.lines[6].last().unwrap(), "Må sjekkes");
        assert!(height(&row) <= TOP - BOTTOM);
    }

    #[test]
    fn a_missing_character_is_a_visible_sign() {
        assert_ne!(placeholder(), '?');
        let (text, replaced) = printable(0, "a\u{1f600}b");
        assert!(replaced);
        assert_eq!(text, format!("a{}b", placeholder()));
        assert_eq!(
            printable(0, "Åse Ødegård"),
            ("Åse Ødegård".to_string(), false)
        );
    }

    #[test]
    fn widths_fill_the_text() {
        for c in [
            Columns::Full,
            Columns::Week,
            Columns::Projects,
            Columns::Report,
        ] {
            let sum: f32 = c.widths().iter().sum();
            assert!((sum - TEXT_W).abs() < 0.05, "{c:?}");
        }
    }
}
