//! Reads a solidtime export: the ZIP file an organisation's administrator
//! downloads from solidtime (Organization → Export).
//!
//! The layout is the one solidtime's `ExportService` writes (export format
//! `1.0`, the same from solidtime 0.22 to 0.24): `meta.json` and one CSV file
//! per table (`organizations.csv`, `members.csv`, `clients.csv`,
//! `projects.csv`, `project_members.csv`, `tasks.csv`, `tags.csv`,
//! `time_entries.csv`, `organization_invitations.csv`). The CSV files are
//! UTF-8 with a header row, comma separated, quoted as RFC 4180 says (a quote
//! inside a field is doubled), and every time is ISO 8601 in UTC
//! (`2026-03-02T08:00:00Z`). Ids are UUIDs, an empty field is "none",
//! booleans are `true`/`false`, money is in cents, and a time entry's tags
//! are a JSON list of tag ids.
//!
//! Columns are read by name, so a column solidtime adds later or moves does
//! no harm; only `id` (in every file) and `start` (in `time_entries.csv`) must
//! be there. Files Puffin does not use (invitations, project members) are not
//! read at all.
//!
//! The file comes from a person, so it is read with limits: at most
//! [`MAX_FILES`] files in the archive, every name a plain relative path, and
//! at most [`MAX_FILE_BYTES`] unpacked per file and [`MAX_TOTAL_BYTES`] in
//! all, counted while unpacking (the sizes in the archive are not trusted).
//! The CSV files are read one row at a time straight into the structs, with
//! at most [`MAX_ROWS`] rows per file and [`MAX_COLUMNS`] fields per row, so
//! memory stays close to the size of what is kept. Nothing is ever written
//! to disk.

use std::collections::HashMap;
use std::io::{Cursor, Read};

use jiff::Timestamp;
use sha2::{Digest, Sha256};

use super::ImportError;

/// The most files an archive may hold (a solidtime export has ten).
pub const MAX_FILES: usize = 64;

/// The most bytes one file may unpack to. A household's export of several
/// years is a few megabytes.
pub const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;

/// The most bytes all the files read may unpack to together.
pub const MAX_TOTAL_BYTES: u64 = 50 * 1024 * 1024;

/// The most rows one file may have.
pub const MAX_ROWS: usize = 100_000;

/// The most columns a row may have (solidtime's widest file has 18).
pub const MAX_COLUMNS: usize = 64;

/// The most tags one time entry may have.
pub const MAX_TAGS: usize = 64;

/// The export format version this reader was written for (`meta.json`).
pub const KNOWN_VERSION: &str = "1.0";

/// The files Puffin reads. Only these are unpacked.
const WANTED: &[&str] = &[
    "meta.json",
    "organizations.csv",
    "members.csv",
    "clients.csv",
    "projects.csv",
    "tasks.csv",
    "tags.csv",
    "time_entries.csv",
];

/// A solidtime organisation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SOrg {
    pub id: String,
    pub name: String,
}

/// A solidtime member: a person in the organisation (`members.csv`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SMember {
    pub id: String,
    pub user_id: Option<String>,
    pub name: String,
    pub email: String,
    pub role: String,
}

/// A solidtime client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SClient {
    pub id: String,
    pub name: String,
    pub archived: bool,
}

/// A solidtime project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SProject {
    pub id: String,
    pub name: String,
    /// As solidtime stores it (`#ef5350`).
    pub color: String,
    pub client_id: Option<String>,
    /// Cents per hour.
    pub billable_rate: Option<i64>,
    pub is_billable: bool,
    pub archived: bool,
    /// Seconds (not in the 1.0 export; read when a later one has it).
    pub estimated_time: Option<i64>,
}

/// A solidtime task (a part of a project).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct STask {
    pub id: String,
    pub name: String,
    pub project_id: Option<String>,
    pub done: bool,
}

/// A solidtime tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct STag {
    pub id: String,
    pub name: String,
}

/// A solidtime time entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SEntry {
    pub id: String,
    pub description: String,
    pub start: Timestamp,
    /// `None`: the entry was running when the export was made.
    pub end: Option<Timestamp>,
    pub billable: bool,
    /// Cents per hour.
    pub billable_rate: Option<i64>,
    /// The member who tracked it (from `member_id`, or from `user_id`
    /// through `members.csv`); `None` when neither is known.
    pub member_id: Option<String>,
    pub organization_id: Option<String>,
    pub project_id: Option<String>,
    pub task_id: Option<String>,
    /// Tag ids.
    pub tags: Vec<String>,
    /// A break (solidtime's `type = break`), not work.
    pub is_break: bool,
}

/// Everything Puffin reads from one export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bundle {
    pub organizations: Vec<SOrg>,
    pub members: Vec<SMember>,
    pub clients: Vec<SClient>,
    pub projects: Vec<SProject>,
    pub tasks: Vec<STask>,
    pub tags: Vec<STag>,
    pub entries: Vec<SEntry>,
    /// The export format version from `meta.json` (empty without one).
    pub version: String,
    /// The SHA-256 of the whole file, in hex.
    pub file_sha256: String,
}

impl Bundle {
    /// Whether the export says it has the format this reader was written
    /// for. Another version is read all the same; the page warns.
    pub fn version_known(&self) -> bool {
        self.version == KNOWN_VERSION
    }
}

/// Reads a solidtime export from the bytes of its ZIP file.
pub fn parse(zip: &[u8]) -> Result<Bundle, ImportError> {
    let files = unpack(zip)?;
    let file = |name: &'static str| files.get(name).map(Vec::as_slice);

    let version = file("meta.json").map(meta_version).unwrap_or_default();
    let members_table = Table::read(
        "members.csv",
        file("members.csv").ok_or(ImportError::MissingFile("members.csv"))?,
    )?;
    let entries_table = Table::read(
        "time_entries.csv",
        file("time_entries.csv").ok_or(ImportError::MissingFile("time_entries.csv"))?,
    )?;
    let optional = |name: &'static str| -> Result<Table, ImportError> {
        match file(name) {
            Some(bytes) => Table::read(name, bytes),
            None => Ok(Table::empty(name)),
        }
    };

    let organizations = optional("organizations.csv")?.map(|t, r| {
        Ok(SOrg {
            id: t.id(r)?,
            name: t.text(r, "name"),
        })
    })?;
    let members = members_table.map(|t, r| {
        Ok(SMember {
            id: t.id(r)?,
            user_id: t.opt(r, "user_id"),
            name: t.text(r, "name"),
            email: t.text(r, "email"),
            role: t.text(r, "role"),
        })
    })?;
    let clients = optional("clients.csv")?.map(|t, r| {
        Ok(SClient {
            id: t.id(r)?,
            name: t.text(r, "name"),
            archived: t.opt(r, "archived_at").is_some(),
        })
    })?;
    let projects = optional("projects.csv")?.map(|t, r| {
        let is_billable = match t.col("is_billable") {
            Some(_) => t.bool(r, "is_billable")?,
            None => t.bool(r, "billable_default")?,
        };
        Ok(SProject {
            id: t.id(r)?,
            name: t.text(r, "name"),
            color: t.text(r, "color"),
            client_id: t.opt(r, "client_id"),
            billable_rate: t.cents(r, "billable_rate")?,
            is_billable,
            archived: t.opt(r, "archived_at").is_some(),
            estimated_time: t.cents(r, "estimated_time")?,
        })
    })?;
    let tasks = optional("tasks.csv")?.map(|t, r| {
        Ok(STask {
            id: t.id(r)?,
            name: t.text(r, "name"),
            project_id: t.opt(r, "project_id"),
            done: t.opt(r, "done_at").is_some(),
        })
    })?;
    let tags = optional("tags.csv")?.map(|t, r| {
        Ok(STag {
            id: t.id(r)?,
            name: t.text(r, "name"),
        })
    })?;

    // The member of an entry: `member_id`, or the member with the entry's
    // `user_id` (one of the two columns must be there).
    let cols = &entries_table.cols;
    if cols.col("member_id").is_none() && cols.col("user_id").is_none() {
        return Err(ImportError::MissingColumn("time_entries.csv", "member_id"));
    }
    cols.need("start")?;
    let member_of_user: HashMap<&str, &str> = members
        .iter()
        .filter_map(|m| m.user_id.as_deref().map(|u| (u, m.id.as_str())))
        .collect();
    let entries = entries_table.map(|t, r| {
        let member_id = t.opt(r, "member_id").or_else(|| {
            t.opt(r, "user_id")
                .and_then(|u| member_of_user.get(u.as_str()).map(|m| (*m).to_string()))
        });
        Ok(SEntry {
            id: t.id(r)?,
            description: t.text(r, "description"),
            start: t.time(r, "start")?.ok_or_else(|| t.bad(r, "start"))?,
            end: t.time(r, "end")?,
            billable: t.bool(r, "billable")?,
            billable_rate: t.cents(r, "billable_rate")?,
            member_id,
            organization_id: t.opt(r, "organization_id"),
            project_id: t.opt(r, "project_id"),
            task_id: t.opt(r, "task_id"),
            tags: t.tag_ids(r, "tags")?,
            is_break: t.opt(r, "type").is_some_and(|v| v == "break"),
        })
    })?;

    Ok(Bundle {
        organizations,
        members,
        clients,
        projects,
        tasks,
        tags,
        entries,
        version,
        file_sha256: sha256_hex(zip),
    })
}

/// The SHA-256 of `bytes` in lower-case hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The `version` in `meta.json`; empty when it is not there or the file is
/// not JSON (the page warns about an unknown version either way).
fn meta_version(bytes: &[u8]) -> String {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|v| {
            v.get("version")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// The archive
// ---------------------------------------------------------------------------

/// The number of files the archive's end record announces, read before the
/// archive is opened (so that a huge directory is refused before it is
/// read). `None` when there is no end record.
fn announced_files(zip: &[u8]) -> Option<usize> {
    const END: &[u8; 4] = b"PK\x05\x06";
    const END_LEN: usize = 22;
    if zip.len() < END_LEN {
        return None;
    }
    // The end record is the last 22 bytes plus a comment of up to 64 KiB.
    let lowest = zip.len().saturating_sub(END_LEN + usize::from(u16::MAX));
    (lowest..=zip.len() - END_LEN)
        .rev()
        .find(|&i| &zip[i..i + 4] == END)
        .map(|i| usize::from(u16::from_le_bytes([zip[i + 10], zip[i + 11]])))
}

/// Whether `name` is a plain relative path: no root, no drive, no `..`, no
/// backslash and no control characters.
fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && !name.contains('\\')
        && !name.contains(':')
        && !name.chars().any(char::is_control)
        && name.split('/').all(|part| part != ".." && part != ".")
}

/// The file `name` stands for among [`WANTED`]: at the top of the archive,
/// or in one folder (an export that was unpacked and packed again).
fn wanted(name: &str) -> Option<&'static str> {
    let base = match name.split_once('/') {
        None => name,
        Some((_, rest)) if !rest.contains('/') => rest,
        Some(_) => return None,
    };
    WANTED.iter().find(|w| **w == base).copied()
}

/// Unpacks the files Puffin reads, with the limits.
fn unpack(zip: &[u8]) -> Result<HashMap<&'static str, Vec<u8>>, ImportError> {
    if !zip.starts_with(b"PK\x03\x04") && !zip.starts_with(b"PK\x05\x06") {
        return Err(ImportError::NotZip);
    }
    match announced_files(zip) {
        None => return Err(ImportError::NotZip),
        // 0xFFFF: a ZIP64 archive, whose real count is elsewhere; an export
        // has ten files.
        Some(n) if n > MAX_FILES || n == usize::from(u16::MAX) => {
            return Err(ImportError::TooManyFiles);
        }
        Some(_) => {}
    }
    let mut archive = zip::ZipArchive::new(Cursor::new(zip)).map_err(|_| ImportError::NotZip)?;
    if archive.len() > MAX_FILES {
        return Err(ImportError::TooManyFiles);
    }
    let mut files = HashMap::new();
    let mut total: u64 = 0;
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).map_err(|_| ImportError::NotZip)?;
        let name = match file.name() {
            Ok(name) => name.into_owned(),
            Err(_) => {
                return Err(ImportError::UnsafeName(
                    String::from_utf8_lossy(file.name_raw()).into_owned(),
                ));
            }
        };
        if !safe_name(&name) {
            return Err(ImportError::UnsafeName(name));
        }
        if file.is_dir() {
            continue;
        }
        let Some(wanted) = wanted(&name) else {
            continue;
        };
        let limit = MAX_FILE_BYTES.min(MAX_TOTAL_BYTES - total);
        if file.size() > limit {
            return Err(ImportError::TooBig);
        }
        let mut data = Vec::new();
        // Counted while unpacking: the announced size may lie. Reading to
        // the end also checks the file's CRC.
        (&mut file)
            .take(limit + 1)
            .read_to_end(&mut data)
            .map_err(|_| ImportError::NotZip)?;
        let len = data.len() as u64;
        if len > limit {
            return Err(ImportError::TooBig);
        }
        total += len;
        if files.insert(wanted, data).is_some() {
            return Err(ImportError::DuplicateFile(wanted));
        }
    }
    Ok(files)
}

// ---------------------------------------------------------------------------
// CSV
// ---------------------------------------------------------------------------

/// One record of a CSV file and the line it starts on.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Record {
    line: usize,
    fields: Vec<String>,
}

/// Reads CSV text one record at a time (RFC 4180: comma separated, a quoted
/// field may hold commas, line breaks and doubled quotes; lines end in LF or
/// CRLF). Only the record being read is held, and a record may have at most
/// [`MAX_COLUMNS`] fields, so a file of millions of tiny rows or one huge
/// row costs no more memory than the rows that are kept. Blank lines are
/// skipped. A quote inside an unquoted field, text after a closing quote, or
/// a quote that never closes is an error.
struct CsvReader<'a> {
    file: &'static str,
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    line: usize,
}

impl<'a> CsvReader<'a> {
    fn new(file: &'static str, text: &'a str) -> Self {
        CsvReader {
            file,
            chars: text.chars().peekable(),
            line: 1,
        }
    }

    fn bad(&self, line: usize) -> ImportError {
        ImportError::BadCsv {
            file: self.file,
            line,
        }
    }

    /// Ends the field being read and adds it to the record.
    fn push(&self, fields: &mut Vec<String>, field: &mut String) -> Result<(), ImportError> {
        if fields.len() >= MAX_COLUMNS {
            return Err(ImportError::TooManyColumns(self.file));
        }
        fields.push(std::mem::take(field));
        Ok(())
    }

    /// The next record, or `None` at the end of the text.
    fn next_record(&mut self) -> Result<Option<Record>, ImportError> {
        while self.chars.peek().is_some() {
            if let Some(record) = self.read_one()? {
                return Ok(Some(record));
            }
        }
        Ok(None)
    }

    /// One line's record; `None` for a blank line.
    fn read_one(&mut self) -> Result<Option<Record>, ImportError> {
        let start = self.line;
        let mut fields = Vec::new();
        let mut field = String::new();
        let mut quoted = false;
        let mut any_quoted = false;
        loop {
            match self.chars.next() {
                None => {
                    self.push(&mut fields, &mut field)?;
                    break;
                }
                Some('"') if field.is_empty() && !quoted => {
                    quoted = true;
                    any_quoted = true;
                    loop {
                        match self.chars.next() {
                            None => return Err(self.bad(start)),
                            Some('"') if self.chars.peek() == Some(&'"') => {
                                self.chars.next();
                                field.push('"');
                            }
                            Some('"') => break,
                            Some(c) => {
                                if c == '\n' {
                                    self.line += 1;
                                }
                                field.push(c);
                            }
                        }
                    }
                    if !matches!(self.chars.peek(), None | Some(',' | '\n' | '\r')) {
                        return Err(self.bad(self.line));
                    }
                }
                Some('"') => return Err(self.bad(self.line)),
                Some(',') => {
                    self.push(&mut fields, &mut field)?;
                    quoted = false;
                }
                Some('\r') if self.chars.peek() == Some(&'\n') => {
                    self.chars.next();
                    self.line += 1;
                    self.push(&mut fields, &mut field)?;
                    break;
                }
                Some('\n') => {
                    self.line += 1;
                    self.push(&mut fields, &mut field)?;
                    break;
                }
                // Only reachable for a lone '\r' after a closing quote.
                Some(_) if quoted => return Err(self.bad(self.line)),
                Some(c) => field.push(c),
            }
        }
        let blank = fields.len() == 1 && fields[0].is_empty() && !any_quoted;
        Ok((!blank).then_some(Record {
            line: start,
            fields,
        }))
    }
}

/// A CSV file: its columns by name, and the reader positioned after the
/// header.
struct Table<'a> {
    cols: Cols,
    width: usize,
    reader: Option<CsvReader<'a>>,
}

impl<'a> Table<'a> {
    /// A file the export does not have: no columns, no rows.
    fn empty(file: &'static str) -> Table<'a> {
        Table {
            cols: Cols {
                file,
                cols: HashMap::new(),
            },
            width: 0,
            reader: None,
        }
    }

    /// Opens a file: UTF-8 (a byte order mark is dropped) with a header
    /// row that has an `id` column.
    fn read(file: &'static str, bytes: &'a [u8]) -> Result<Table<'a>, ImportError> {
        let text = std::str::from_utf8(bytes).map_err(|_| ImportError::NotUtf8(file))?;
        let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
        let mut reader = CsvReader::new(file, text);
        let Some(header) = reader.next_record()? else {
            return Err(ImportError::MissingColumn(file, "id"));
        };
        let mut cols = HashMap::new();
        for (i, name) in header.fields.iter().enumerate() {
            cols.entry(name.trim().to_string()).or_insert(i);
        }
        let table = Table {
            cols: Cols { file, cols },
            width: header.fields.len(),
            reader: Some(reader),
        };
        table.cols.need("id")?;
        Ok(table)
    }

    /// Every row made into a `T` as it is read, in the file's order. Each
    /// row must be exactly as wide as the header, and a file may have at
    /// most [`MAX_ROWS`] rows.
    fn map<T>(
        self,
        mut f: impl FnMut(&Cols, &Record) -> Result<T, ImportError>,
    ) -> Result<Vec<T>, ImportError> {
        let Table {
            cols,
            width,
            reader,
        } = self;
        let mut out = Vec::new();
        let Some(mut reader) = reader else {
            return Ok(out);
        };
        while let Some(record) = reader.next_record()? {
            if out.len() >= MAX_ROWS {
                return Err(ImportError::TooManyRows(cols.file));
            }
            if record.fields.len() != width {
                return Err(ImportError::BadCsv {
                    file: cols.file,
                    line: record.line,
                });
            }
            out.push(f(&cols, &record)?);
        }
        Ok(out)
    }
}

/// The columns of a file by name, and how a row's fields are read.
struct Cols {
    file: &'static str,
    cols: HashMap<String, usize>,
}

impl Cols {
    fn col(&self, name: &str) -> Option<usize> {
        self.cols.get(name).copied()
    }

    fn need(&self, name: &'static str) -> Result<usize, ImportError> {
        self.col(name)
            .ok_or(ImportError::MissingColumn(self.file, name))
    }

    fn bad(&self, r: &Record, column: &str) -> ImportError {
        ImportError::BadValue {
            file: self.file,
            line: r.line,
            column: column.to_string(),
        }
    }

    /// The field as it is (empty when the column is not there).
    fn raw<'r>(&self, r: &'r Record, name: &str) -> &'r str {
        self.col(name)
            .and_then(|i| r.fields.get(i))
            .map(String::as_str)
            .unwrap_or("")
    }

    /// The field trimmed; `None` when it is empty or the column is not
    /// there (an empty field means "none" in the export).
    fn opt(&self, r: &Record, name: &str) -> Option<String> {
        let v = self.raw(r, name).trim();
        (!v.is_empty()).then(|| v.to_string())
    }

    /// The field as text (descriptions and names keep their inner spaces).
    fn text(&self, r: &Record, name: &str) -> String {
        self.raw(r, name).to_string()
    }

    /// The row's id, which every row must have.
    fn id(&self, r: &Record) -> Result<String, ImportError> {
        self.opt(r, "id").ok_or_else(|| self.bad(r, "id"))
    }

    fn bool(&self, r: &Record, name: &str) -> Result<bool, ImportError> {
        match self.raw(r, name).trim() {
            "true" | "1" => Ok(true),
            "false" | "0" | "" => Ok(false),
            _ => Err(self.bad(r, name)),
        }
    }

    /// A whole, non-negative number (cents, seconds).
    fn cents(&self, r: &Record, name: &str) -> Result<Option<i64>, ImportError> {
        match self.opt(r, name) {
            None => Ok(None),
            Some(v) => match v.parse::<i64>() {
                Ok(n) if n >= 0 => Ok(Some(n)),
                _ => Err(self.bad(r, name)),
            },
        }
    }

    /// A time with an offset (`2026-03-02T08:00:00Z`).
    fn time(&self, r: &Record, name: &str) -> Result<Option<Timestamp>, ImportError> {
        match self.opt(r, name) {
            None => Ok(None),
            Some(v) => v
                .parse::<Timestamp>()
                .map(Some)
                .map_err(|_| self.bad(r, name)),
        }
    }

    /// A JSON list of tag ids; empty or `null` is no tags. At most
    /// [`MAX_TAGS`]: a longer list is refused before it is read (a tag id is
    /// a UUID, so the list's length in bytes bounds it).
    fn tag_ids(&self, r: &Record, name: &str) -> Result<Vec<String>, ImportError> {
        let too_many = || ImportError::TooManyTags {
            file: self.file,
            line: r.line,
        };
        match self.opt(r, name).as_deref() {
            None | Some("null") => Ok(Vec::new()),
            Some(v) if v.len() > MAX_TAGS * 64 => Err(too_many()),
            Some(v) => {
                let tags = serde_json::from_str::<Vec<String>>(v).map_err(|_| self.bad(r, name))?;
                if tags.len() > MAX_TAGS {
                    return Err(too_many());
                }
                Ok(tags)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every record of `text`.
    fn csv_records(file: &'static str, text: &str) -> Result<Vec<Record>, ImportError> {
        let mut reader = CsvReader::new(file, text);
        let mut out = Vec::new();
        while let Some(r) = reader.next_record()? {
            out.push(r);
        }
        Ok(out)
    }

    fn fields(text: &str) -> Vec<Vec<String>> {
        csv_records("t.csv", text)
            .unwrap()
            .into_iter()
            .map(|r| r.fields)
            .collect()
    }

    #[test]
    fn csv_reads_quotes_commas_and_line_breaks() {
        assert_eq!(
            fields("a,b,c\n\"x, \"\"y\"\"\",,\"line\r\nbreak\"\r\n1,2,3"),
            vec![
                vec!["a", "b", "c"],
                vec!["x, \"y\"", "", "line\r\nbreak"],
                vec!["1", "2", "3"],
            ]
        );
    }

    #[test]
    fn csv_skips_blank_lines_and_keeps_line_numbers() {
        let records = csv_records("t.csv", "id\n\n\"a\nb\"\nc\n").unwrap();
        let lines: Vec<usize> = records.iter().map(|r| r.line).collect();
        assert_eq!(lines, vec![1, 3, 5]);
        // A quoted empty field is a record, not a blank line.
        assert_eq!(fields("id\n\"\"\n"), vec![vec!["id"], vec![""]]);
    }

    #[test]
    fn csv_refuses_stray_quotes() {
        for bad in ["a\"b\n", "\"a\"b\n", "\"never closed\n"] {
            assert!(
                matches!(
                    csv_records("t.csv", bad),
                    Err(ImportError::BadCsv { file: "t.csv", .. })
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn names_must_be_plain_relative_paths() {
        for ok in ["time_entries.csv", "export/time_entries.csv", "a/b/c.txt"] {
            assert!(safe_name(ok), "{ok}");
        }
        for bad in [
            "../time_entries.csv",
            "a/../../b",
            "/etc/passwd",
            "C:/x.csv",
            "a\\b.csv",
            "./x",
            "",
            "a\u{0}b",
        ] {
            assert!(!safe_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn wanted_files_at_the_top_or_in_one_folder() {
        assert_eq!(wanted("tags.csv"), Some("tags.csv"));
        assert_eq!(wanted("export_1/tags.csv"), Some("tags.csv"));
        assert_eq!(wanted("a/b/tags.csv"), None);
        assert_eq!(wanted("project_members.csv"), None);
    }

    #[test]
    fn garbage_is_not_a_zip() {
        assert!(matches!(parse(b"hello"), Err(ImportError::NotZip)));
        assert!(matches!(parse(b""), Err(ImportError::NotZip)));
        assert!(matches!(
            parse(b"PK\x03\x04 not really"),
            Err(ImportError::NotZip)
        ));
    }

    #[test]
    fn sha256_is_hex() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
