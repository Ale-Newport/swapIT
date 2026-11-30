//! Spreadsheets: several workbooks into one (each sheet keeps its formatting, formulas, charts,
//! validations and filters), one workbook into a file per sheet, and many tables stacked into one.
//!
//! Merging and splitting go through LibreOffice's flat XML format (`.fods`): every file becomes
//! one XML document, the documents are combined here with their style names kept apart and their
//! sheet references renamed, and LibreOffice writes the result as Excel (or ODS) again. That keeps
//! whatever LibreOffice understands of the file, which is nearly everything a spreadsheet holds.
//! Stacking rows only needs the values, so it reads the files directly (CSV here, Excel and ODS
//! with `calamine`) and writes CSV or a plain `.xlsx` without any helper program.

use super::pptx::escape;
use crate::error::{AppError, AppResult, ErrorKind};
use once_cell::sync::Lazy;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;

// ------------------------------------------------------------------ tiny XML scanner

/// The inner range of the first `<tag …>…</tag>` (empty when the element is `<tag/>`).
fn section(xml: &str, tag: &str) -> Option<(usize, usize)> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut from = 0;
    while let Some(at) = xml[from..].find(&open).map(|i| i + from) {
        let next = xml[at + open.len()..].chars().next();
        if matches!(next, Some('>' | ' ' | '/' | '\n' | '\t' | '\r')) {
            let tag_end = at + tag_end(&xml[at..])?;
            if xml[..tag_end].ends_with('/') {
                return Some((tag_end + 1, tag_end + 1));
            }
            let end = tag_end + 1 + xml[tag_end + 1..].find(&close)?;
            return Some((tag_end + 1, end));
        }
        from = at + open.len();
    }
    None
}

/// Index of the `>` that ends the tag starting at `s[0]`, skipping quoted attribute values.
fn tag_end(s: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (i, b) in s.bytes().enumerate() {
        match (quote, b) {
            (Some(q), _) if b == q => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') => quote = Some(b),
            (None, b'>') => return Some(i),
            _ => {}
        }
    }
    None
}

/// The top-level elements of `inner`, as byte ranges.
fn children(inner: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while let Some(lt) = inner[i..].find('<').map(|p| p + i) {
        let rest = &inner[lt..];
        if rest.starts_with("<!--") {
            i = lt + rest.find("-->").map(|p| p + 3).unwrap_or(rest.len());
            continue;
        }
        if rest.starts_with("<![CDATA[") {
            i = lt + rest.find("]]>").map(|p| p + 3).unwrap_or(rest.len());
            continue;
        }
        let Some(end) = tag_end(rest).map(|e| lt + e) else { break };
        if rest.starts_with("<?") {
            i = end + 1;
            continue;
        }
        if rest.starts_with("</") {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                out.push((start, end + 1));
            }
        } else if inner[..end].ends_with('/') {
            if depth == 0 {
                out.push((lt, end + 1));
            }
        } else {
            if depth == 0 {
                start = lt;
            }
            depth += 1;
        }
        i = end + 1;
    }
    out
}

fn element_name(fragment: &str) -> &str {
    let body = fragment.trim_start().trim_start_matches('<');
    let end = body.find(|c: char| c.is_whitespace() || c == '>' || c == '/').unwrap_or(body.len());
    &body[..end]
}

static ATTR: Lazy<Regex> = Lazy::new(|| Regex::new(r#"([\w.-]+:[\w.-]+)="([^"]*)""#).unwrap());
static START_TAG: Lazy<Regex> = Lazy::new(|| Regex::new(r#"<([A-Za-z][\w.-]*:[\w.-]+)((?:\s+[\w.-]+:[\w.-]+="[^"]*")*)\s*(/?)>"#).unwrap());

fn attr<'a>(fragment: &'a str, name: &str) -> Option<&'a str> {
    let head = &fragment[..tag_end(fragment).unwrap_or(fragment.len())];
    ATTR.captures_iter(head).find(|c| &c[1] == name).map(|c| c.get(2).unwrap().as_str())
}

fn xml_unescape(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&apos;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

// ------------------------------------------------------------------ renaming

/// Style names of one file, kept apart by what they name: the same name can be a cell style
/// and a page style at once.
#[derive(Default)]
struct Renames {
    styles: HashMap<String, String>,
    data: HashMap<String, String>,
    pages: HashMap<String, String>,
    layouts: HashMap<String, String>,
    validations: HashMap<String, String>,
}

impl Renames {
    fn family_of_declaration(element: &str) -> &'static str {
        match element {
            "style:master-page" => "pages",
            "style:page-layout" => "layouts",
            e if e.starts_with("number:") => "data",
            _ => "styles",
        }
    }

    fn map(&self, family: &str) -> &HashMap<String, String> {
        match family {
            "pages" => &self.pages,
            "layouts" => &self.layouts,
            "data" => &self.data,
            "validations" => &self.validations,
            _ => &self.styles,
        }
    }

    fn map_mut(&mut self, family: &str) -> &mut HashMap<String, String> {
        match family {
            "pages" => &mut self.pages,
            "layouts" => &mut self.layouts,
            "data" => &mut self.data,
            "validations" => &mut self.validations,
            _ => &mut self.styles,
        }
    }

    /// The new name for attribute `qname`'s value on `element`, if it is renamed.
    fn lookup(&self, element: &str, qname: &str, value: &str) -> Option<&String> {
        let family = match qname {
            "style:name" => Self::family_of_declaration(element),
            "style:master-page-name" => "pages",
            "style:page-layout-name" => "layouts",
            "style:data-style-name" | "style:percentage-data-style-name" => "data",
            "table:content-validation-name" => "validations",
            "table:name" if element == "table:content-validation" => "validations",
            "style:apply-style-name" if !self.styles.contains_key(value) => "data",
            q if q.ends_with("style-name") => "styles",
            _ => return None,
        };
        self.map(family).get(value)
    }

    fn is_empty(&self) -> bool {
        self.styles.is_empty() && self.data.is_empty() && self.pages.is_empty() && self.layouts.is_empty() && self.validations.is_empty()
    }

    /// Rewrite every reference in `fragment`. Charts embedded in the sheet are documents of their
    /// own with their own style names; those are left alone.
    fn apply(&self, fragment: &str) -> String {
        if self.is_empty() {
            return fragment.to_string();
        }
        let mut out = String::with_capacity(fragment.len());
        let mut rest = fragment;
        while let Some(at) = rest.find("<office:document") {
            out.push_str(&self.apply_flat(&rest[..at]));
            let end = rest[at..].find("</office:document>").map(|e| at + e + "</office:document>".len()).unwrap_or(rest.len());
            out.push_str(&rest[at..end]);
            rest = &rest[end..];
        }
        out.push_str(&self.apply_flat(rest));
        out
    }

    fn apply_flat(&self, fragment: &str) -> String {
        START_TAG
            .replace_all(fragment, |c: &regex::Captures| {
                let element = &c[1];
                let attrs = ATTR.replace_all(&c[2], |a: &regex::Captures| match self.lookup(element, &a[1], &a[2]) {
                    Some(new) => format!("{}=\"{}\"", &a[1], new),
                    None => a[0].to_string(),
                });
                format!("<{element}{attrs}{}>", &c[3])
            })
            .into_owned()
    }
}

/// Attributes that hold cell references and formulas.
fn holds_references(qname: &str) -> bool {
    let local = qname.rsplit(':').next().unwrap_or(qname);
    qname == "xlink:href" || ["formula", "condition", "address", "expression", "range"].iter().any(|k| local.contains(k))
}

fn quote_sheet(name: &str) -> String {
    format!("'{}'", name.replace('\'', "''"))
}

/// Point references to renamed sheets at their new names, in every formula and range of
/// `fragment`. Placeholders first, so two sheets trading names cannot be confused.
fn rename_sheet_refs(fragment: &str, renames: &[(String, String)]) -> String {
    let renames: Vec<&(String, String)> = renames.iter().filter(|(old, new)| old != new).collect();
    if renames.is_empty() {
        return fragment.to_string();
    }
    let patterns: Vec<(Regex, Option<Regex>)> = renames
        .iter()
        .map(|(old, _)| {
            let quoted = Regex::new(&regex::escape(&format!("{}.", escape(&quote_sheet(old))))).unwrap();
            let bare = Regex::new(r"^[A-Za-z_]\w*$").unwrap().is_match(old).then(|| Regex::new(&format!(r"(^|[^\w'.])(\$?){}\.", regex::escape(old))).unwrap());
            (quoted, bare)
        })
        .collect();
    ATTR.replace_all(fragment, |a: &regex::Captures| {
        if !holds_references(&a[1]) {
            return a[0].to_string();
        }
        let mut value = a[2].to_string();
        for (i, (quoted, bare)) in patterns.iter().enumerate() {
            let token = format!("\u{E000}{i}\u{E001}.");
            value = quoted.replace_all(&value, token.as_str()).into_owned();
            if let Some(bare) = bare {
                value = bare.replace_all(&value, format!("${{1}}${{2}}{token}").as_str()).into_owned();
            }
        }
        for (i, (_, new)) in renames.iter().enumerate() {
            value = value.replace(&format!("\u{E000}{i}\u{E001}"), &escape(&quote_sheet(new)));
        }
        format!("{}=\"{}\"", &a[1], value)
    })
    .into_owned()
}

/// A sheet name Excel accepts: no `[]*?:/\`, at most 31 characters, not wrapped in quotes.
pub fn clean_sheet_name(raw: &str) -> String {
    let cleaned: String = raw.chars().map(|c| if "[]*?:/\\".contains(c) { '-' } else { c }).collect();
    let cleaned = cleaned.trim().trim_matches('\'').trim();
    let cut: String = cleaned.chars().take(31).collect();
    let cut = cut.trim().to_string();
    if cut.is_empty() {
        "Sheet".to_string()
    } else {
        cut
    }
}

fn unique_sheet_name(base: &str, taken: &mut HashSet<String>) -> String {
    let mut name = base.to_string();
    let mut n = 2;
    while taken.contains(&name.to_lowercase()) {
        let tail = format!(" ({n})");
        let room = 31usize.saturating_sub(tail.chars().count());
        name = format!("{}{tail}", base.chars().take(room).collect::<String>().trim_end());
        n += 1;
    }
    taken.insert(name.to_lowercase());
    name
}

// ------------------------------------------------------------------ merge

/// One workbook as flat XML, and what to call its sheet when it has only one.
pub struct Book {
    pub xml: String,
    pub label: String,
}

#[derive(Debug, Default, PartialEq)]
pub struct MergeReport {
    pub sheets: usize,
    pub skipped_pivots: bool,
}

const ANONYMOUS_FILTER: &str = "__Anonymous_Sheet_DB__";

fn tables(spreadsheet: &str) -> Vec<(usize, usize)> {
    children(spreadsheet).into_iter().filter(|&(s, e)| element_name(&spreadsheet[s..e]) == "table:table").collect()
}

/// Named elements (`style:name`) of a styles section, by name.
fn named(inner: &str) -> Vec<(String, String)> {
    children(inner)
        .into_iter()
        .map(|(s, e)| inner[s..e].to_string())
        .filter_map(|el| attr(&el, "style:name").map(|n| (n.to_string(), el.clone())))
        .collect()
}

/// Insert `text` just before `</tag>` of the first such section, or create the section before
/// `before` when the document has none.
fn add_to_section(xml: &mut String, tag: &str, text: &str, before: &str) {
    if text.is_empty() {
        return;
    }
    match section(xml, tag) {
        Some((s, e)) if s == e && xml[..s].ends_with("/>") => {
            let open_at = xml[..s].rfind('<').unwrap_or(s);
            xml.replace_range(open_at..s, &format!("<{tag}>{text}</{tag}>"));
        }
        Some((_, e)) => xml.insert_str(e, text),
        None => {
            if let Some(at) = xml.find(before) {
                xml.insert_str(at, &format!("<{tag}>{text}</{tag}>"));
            }
        }
    }
}

/// Every sheet of every book, in order, into one flat XML document. Each book with a single
/// sheet names it after the file; sheets with clashing names are numbered.
pub fn merge_books(books: &[Book]) -> AppResult<(String, MergeReport)> {
    let first = books.first().ok_or_else(|| AppError::invalid("Nothing to merge."))?;
    let mut out = first.xml.clone();
    let mut report = MergeReport::default();
    let mut taken: HashSet<String> = HashSet::new();

    // The first book's sheets, renamed in place when it has only one.
    {
        let (s, e) = section(&out, "office:spreadsheet").ok_or_else(|| not_a_spreadsheet(&first.label))?;
        let spreadsheet = out[s..e].to_string();
        let list = tables(&spreadsheet);
        let mut renames = Vec::new();
        for &(ts, te) in &list {
            let old = xml_unescape(attr(&spreadsheet[ts..te], "table:name").unwrap_or("Sheet"));
            let wanted = if list.len() == 1 { clean_sheet_name(&first.label) } else { old.clone() };
            renames.push((old, unique_sheet_name(&wanted, &mut taken)));
        }
        report.sheets += list.len();
        if renames.iter().any(|(a, b)| a != b) {
            let renamed = rename_sheet_refs(&spreadsheet, &renames);
            let renamed = rename_table_names(&renamed, &renames);
            out.replace_range(s..e, &renamed);
        }
    }

    for (k, book) in books.iter().enumerate().skip(1) {
        let suffix = format!("_m{k}");
        let doc = &book.xml;
        let (ss, se) = section(doc, "office:spreadsheet").ok_or_else(|| not_a_spreadsheet(&book.label))?;
        let spreadsheet = &doc[ss..se];
        if spreadsheet.contains("<table:data-pilot-tables") {
            report.skipped_pivots = true;
        }

        // Styles: automatic ones always get a name of their own; shared (named) ones only when
        // the first book already has a different style by that name.
        let mut renames = Renames::default();
        let auto = section(doc, "office:automatic-styles").map(|(s, e)| &doc[s..e]).unwrap_or("");
        for (name, el) in named(auto) {
            let family = Renames::family_of_declaration(element_name(&el));
            renames.map_mut(family).insert(name.clone(), format!("{name}{suffix}"));
        }
        let masters = section(doc, "office:master-styles").map(|(s, e)| &doc[s..e]).unwrap_or("");
        for (name, _) in named(masters) {
            renames.pages.insert(name.clone(), format!("{name}{suffix}"));
        }
        let common = section(doc, "office:styles").map(|(s, e)| &doc[s..e]).unwrap_or("");
        let mine: HashMap<String, String> = section(&out, "office:styles").map(|(s, e)| named(&out[s..e]).into_iter().collect()).unwrap_or_default();
        let mut new_common = Vec::new();
        for (name, el) in named(common) {
            match mine.get(&name) {
                Some(existing) if *existing == el => {}
                Some(_) => {
                    let family = Renames::family_of_declaration(element_name(&el));
                    renames.map_mut(family).insert(name.clone(), format!("{name}{suffix}"));
                    new_common.push(el);
                }
                None => new_common.push(el),
            }
        }
        let validations_inner = section(spreadsheet, "table:content-validations").map(|(s, e)| &spreadsheet[s..e]).unwrap_or("");
        for (s, e) in children(validations_inner) {
            if let Some(name) = attr(&validations_inner[s..e], "table:name") {
                renames.validations.insert(name.to_string(), format!("{name}{suffix}"));
            }
        }

        // Sheets: named after the file when there is only one, numbered when a name is taken.
        let list = tables(spreadsheet);
        let mut sheet_renames = Vec::new();
        for &(ts, te) in &list {
            let old = xml_unescape(attr(&spreadsheet[ts..te], "table:name").unwrap_or("Sheet"));
            let wanted = if list.len() == 1 { clean_sheet_name(&book.label) } else { clean_sheet_name(&old) };
            sheet_renames.push((old, unique_sheet_name(&wanted, &mut taken)));
        }
        report.sheets += list.len();
        let carry = |fragment: &str| -> String { rename_sheet_refs(&renames.apply(fragment), &sheet_renames) };

        let tables_text: String = list.iter().map(|&(ts, te)| carry(&spreadsheet[ts..te])).collect();
        let tables_text = rename_table_names(&tables_text, &sheet_renames);
        let validations_text = carry(validations_inner);
        let named_ranges = section(spreadsheet, "table:named-expressions").map(|(s, e)| &spreadsheet[s..e]).unwrap_or("");
        let existing_ranges: HashSet<String> = section(&out, "table:named-expressions")
            .map(|(s, e)| children(&out[s..e]).into_iter().filter_map(|(a, b)| attr(&out[s..e][a..b], "table:name").map(str::to_string)).collect())
            .unwrap_or_default();
        let named_text: String = children(named_ranges)
            .into_iter()
            .map(|(a, b)| &named_ranges[a..b])
            .filter(|el| attr(el, "table:name").is_some_and(|n| !existing_ranges.contains(n)))
            .map(carry)
            .collect();
        // A sheet's own filter (AutoFilter) is named after the sheet's position, which changed.
        let offset = report.sheets - list.len();
        let filters = section(spreadsheet, "table:database-ranges").map(|(s, e)| &spreadsheet[s..e]).unwrap_or("");
        let filters_text: String = children(filters)
            .into_iter()
            .map(|(a, b)| &filters[a..b])
            .filter_map(|el| {
                let n: usize = attr(el, "table:name")?.strip_prefix(ANONYMOUS_FILTER)?.parse().ok()?;
                Some(carry(el).replacen(&format!("{ANONYMOUS_FILTER}{n}\""), &format!("{ANONYMOUS_FILTER}{}\"", n + offset), 1))
            })
            .collect();

        let fonts = section(doc, "office:font-face-decls").map(|(s, e)| &doc[s..e]).unwrap_or("");
        let my_fonts: HashSet<String> = section(&out, "office:font-face-decls").map(|(s, e)| named(&out[s..e]).into_iter().map(|(n, _)| n).collect()).unwrap_or_default();
        let fonts_text: String = named(fonts).into_iter().filter(|(n, _)| !my_fonts.contains(n)).map(|(_, el)| el).collect();

        add_to_section(&mut out, "office:font-face-decls", &fonts_text, "<office:styles");
        add_to_section(&mut out, "office:styles", &renames.apply(&new_common.concat()), "<office:automatic-styles");
        add_to_section(&mut out, "office:automatic-styles", &renames.apply(auto), "<office:master-styles");
        add_to_section(&mut out, "office:master-styles", &renames.apply(masters), "<office:body");

        // Into the spreadsheet: validations before the sheets, the sheets after the last one,
        // named ranges and filters after them.
        let (s, e) = section(&out, "office:spreadsheet").ok_or_else(|| not_a_spreadsheet(&first.label))?;
        let mut body = out[s..e].to_string();
        if !validations_text.trim().is_empty() {
            let at = tables(&body).first().map(|t| t.0).unwrap_or(body.len());
            match section(&body, "table:content-validations") {
                Some(_) => add_to_section(&mut body, "table:content-validations", &validations_text, ""),
                None => body.insert_str(at, &format!("<table:content-validations>{validations_text}</table:content-validations>")),
            }
        }
        let after_tables = tables(&body).last().map(|t| t.1).unwrap_or(body.len());
        body.insert_str(after_tables, &tables_text);
        if !named_text.is_empty() {
            match section(&body, "table:named-expressions") {
                Some(_) => add_to_section(&mut body, "table:named-expressions", &named_text, ""),
                None => {
                    let at = tables(&body).last().map(|t| t.1).unwrap_or(body.len());
                    body.insert_str(at, &format!("<table:named-expressions>{named_text}</table:named-expressions>"));
                }
            }
        }
        if !filters_text.is_empty() {
            match section(&body, "table:database-ranges") {
                Some(_) => add_to_section(&mut body, "table:database-ranges", &filters_text, ""),
                None => {
                    let at = section(&body, "table:named-expressions")
                        .map(|(_, e)| e + "</table:named-expressions>".len())
                        .or_else(|| tables(&body).last().map(|t| t.1))
                        .unwrap_or(body.len());
                    body.insert_str(at, &format!("<table:database-ranges>{filters_text}</table:database-ranges>"));
                }
            }
        }
        out.replace_range(s..e, &body);
    }
    Ok((out, report))
}

/// `table:name` of each sheet itself (references were handled by [`rename_sheet_refs`]).
fn rename_table_names(fragment: &str, renames: &[(String, String)]) -> String {
    let mut used = vec![false; renames.len()];
    START_TAG
        .replace_all(fragment, |c: &regex::Captures| {
            if &c[1] != "table:table" {
                return c[0].to_string();
            }
            let current = xml_unescape(c[2].split("table:name=\"").nth(1).and_then(|r| r.split('"').next()).unwrap_or(""));
            // Each sheet once; a chart's own little table is not a sheet and matches nothing.
            let found = renames.iter().enumerate().find(|(i, (old, _))| !used[*i] && *old == current).map(|(i, r)| (i, r.1.clone()));
            match found {
                Some((i, new)) => {
                    used[i] = true;
                    let attrs = ATTR.replace_all(&c[2], |a: &regex::Captures| {
                        if &a[1] == "table:name" {
                            format!("table:name=\"{}\"", escape(&new))
                        } else {
                            a[0].to_string()
                        }
                    });
                    format!("<table:table{attrs}{}>", &c[3])
                }
                None => c[0].to_string(),
            }
        })
        .into_owned()
}

fn not_a_spreadsheet(label: &str) -> AppError {
    AppError::new(ErrorKind::InvalidInput, format!("“{label}” is not a spreadsheet."))
}

/// The names of the sheets in a flat XML workbook.
pub fn sheet_names(xml: &str) -> Vec<String> {
    let Some((s, e)) = section(xml, "office:spreadsheet") else { return Vec::new() };
    let body = &xml[s..e];
    tables(body).into_iter().filter_map(|(a, b)| attr(&body[a..b], "table:name").map(xml_unescape)).collect()
}

/// The workbook with only sheet `index` left.
pub fn only_sheet(xml: &str, index: usize) -> Option<String> {
    let (s, e) = section(xml, "office:spreadsheet")?;
    let body = &xml[s..e];
    let list = tables(body);
    let keep = *list.get(index)?;
    let keep_name = attr(&body[keep.0..keep.1], "table:name").map(xml_unescape).unwrap_or_default();
    let mut new_body = String::with_capacity(body.len());
    let mut cursor = 0;
    for &(ts, te) in &list {
        new_body.push_str(&body[cursor..ts]);
        if (ts, te) == keep {
            new_body.push_str(&body[ts..te]);
        }
        cursor = te;
    }
    new_body.push_str(&body[cursor..]);
    // Filters on the other sheets went with them.
    if let Some((fs, fe)) = section(&new_body, "table:database-ranges") {
        let inner = new_body[fs..fe].to_string();
        let kept: String = children(&inner)
            .into_iter()
            .map(|(a, b)| &inner[a..b])
            .filter(|el| attr(el, "table:target-range-address").is_some_and(|r| r.contains(&quote_sheet(&keep_name)) || r.starts_with(&format!("{keep_name}.")) || r.starts_with(&format!("${keep_name}."))))
            .collect();
        new_body.replace_range(fs..fe, &kept);
    }
    let mut out = xml.to_string();
    out.replace_range(s..e, &new_body);
    Some(out)
}

// ------------------------------------------------------------------ tables of values

#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Empty,
    Text(String),
    Number(f64),
    Bool(bool),
    /// An Excel serial date; `true` when it has a time of day.
    Date(f64, bool),
}

impl Cell {
    fn text(&self) -> String {
        match self {
            Cell::Empty => String::new(),
            Cell::Text(s) => s.clone(),
            Cell::Number(n) => format_number(*n),
            Cell::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
            Cell::Date(d, _) => format_date(*d),
        }
    }
}

fn format_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// `2026-11-30` or `2026-11-30 14:05:00` from an Excel serial date.
fn format_date(serial: f64) -> String {
    let days = serial.floor() as i64;
    // Excel's day 0 is 1899-12-30 (counting the 1900 leap-year bug).
    let (y, m, d) = civil_from_days(days - 25569);
    let secs = ((serial - serial.floor()) * 86400.0).round() as i64;
    if secs == 0 {
        format!("{y:04}-{m:02}-{d:02}")
    } else {
        format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60)
    }
}

/// Days since 1970-01-01 → (year, month, day). Howard Hinnant's algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub type Table = Vec<Vec<Cell>>;

/// Text from a file that may not be UTF-8 (Excel's CSV export on a Mac is often Latin-1).
fn decode_text(bytes: &[u8]) -> (String, bool) {
    let (bytes, bom) = match bytes.strip_prefix(b"\xEF\xBB\xBF") {
        Some(rest) => (rest, true),
        None => (bytes, false),
    };
    match std::str::from_utf8(bytes) {
        Ok(s) => (s.to_string(), bom),
        Err(_) => (bytes.iter().map(|&b| b as char).collect(), bom),
    }
}

/// The separator a CSV file uses: tab for `.tsv`, otherwise whichever of `, ; tab |` appears
/// most in its first line.
pub fn sniff_delimiter(text: &str, ext: &str) -> char {
    if ext == "tsv" || ext == "tab" {
        return '\t';
    }
    let first = text.lines().next().unwrap_or("");
    let mut in_quotes = false;
    let mut counts = [0usize; 4];
    for c in first.chars() {
        match c {
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => counts[0] += 1,
            ';' if !in_quotes => counts[1] += 1,
            '\t' if !in_quotes => counts[2] += 1,
            '|' if !in_quotes => counts[3] += 1,
            _ => {}
        }
    }
    let best = counts.iter().enumerate().max_by_key(|(_, n)| **n).map(|(i, _)| i).unwrap_or(0);
    if counts[best] == 0 {
        ','
    } else {
        [',', ';', '\t', '|'][best]
    }
}

/// RFC 4180 parsing: quoted fields, doubled quotes, line breaks inside quotes.
pub fn parse_csv(text: &str, delimiter: char) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();
    let mut any = false;
    while let Some(c) = chars.next() {
        any = true;
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if field.is_empty() => in_quotes = true,
            c if c == delimiter => row.push(std::mem::take(&mut field)),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            '\n' => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            c => field.push(c),
        }
    }
    if any && (!field.is_empty() || !row.is_empty()) {
        row.push(field);
        rows.push(row);
    }
    rows
}

pub fn write_csv(rows: &[Vec<String>], delimiter: char, bom: bool) -> String {
    let mut out = String::new();
    if bom {
        out.push('\u{FEFF}');
    }
    for row in rows {
        let line: Vec<String> = row
            .iter()
            .map(|f| {
                if f.contains(delimiter) || f.contains('"') || f.contains('\n') || f.contains('\r') {
                    format!("\"{}\"", f.replace('"', "\"\""))
                } else {
                    f.clone()
                }
            })
            .collect();
        out.push_str(&line.join(&delimiter.to_string()));
        out.push('\n');
    }
    out
}

/// A CSV value that is plainly a number becomes one; `007`, long ids and the like stay text.
/// Files separated by `;` are usually written with a decimal comma (`1,5`).
fn csv_cell(raw: &str, decimal_comma: bool) -> Cell {
    static NUMBER: Lazy<Regex> = Lazy::new(|| Regex::new(r"^-?(0|[1-9]\d{0,14})(\.\d+)?$").unwrap());
    static COMMA_NUMBER: Lazy<Regex> = Lazy::new(|| Regex::new(r"^-?(0|[1-9]\d{0,14})(,\d+)?$").unwrap());
    if raw.is_empty() {
        Cell::Empty
    } else if NUMBER.is_match(raw) {
        raw.parse().map(Cell::Number).unwrap_or_else(|_| Cell::Text(raw.to_string()))
    } else if decimal_comma && COMMA_NUMBER.is_match(raw) {
        raw.replace(',', ".").parse().map(Cell::Number).unwrap_or_else(|_| Cell::Text(raw.to_string()))
    } else {
        Cell::Text(raw.to_string())
    }
}

pub struct CsvFile {
    pub rows: Vec<Vec<String>>,
    pub delimiter: char,
    pub bom: bool,
}

pub fn read_csv(path: &Path) -> AppResult<CsvFile> {
    let (text, bom) = decode_text(&std::fs::read(path)?);
    let delimiter = sniff_delimiter(&text, &crate::paths::extension(path));
    Ok(CsvFile { rows: parse_csv(&text, delimiter), delimiter, bom })
}

/// The first sheet of an Excel or OpenDocument workbook, as values.
pub fn read_first_sheet(path: &Path) -> AppResult<Table> {
    use calamine::{open_workbook_auto, Data, Reader};
    let unreadable = |e: &dyn std::fmt::Display| {
        AppError::with_details(ErrorKind::InvalidInput, format!("“{}” could not be read as a spreadsheet.", crate::paths::display_name(path)), e.to_string())
    };
    let mut book = open_workbook_auto(path).map_err(|e| unreadable(&e))?;
    let Some(range) = book.worksheet_range_at(0) else { return Ok(Vec::new()) };
    let range = range.map_err(|e| unreadable(&e))?;
    Ok(range
        .rows()
        .map(|row| {
            row.iter()
                .map(|d| match d {
                    Data::Empty => Cell::Empty,
                    Data::String(s) => Cell::Text(s.clone()),
                    Data::Float(f) => Cell::Number(*f),
                    Data::Int(i) => Cell::Number(*i as f64),
                    Data::Bool(b) => Cell::Bool(*b),
                    Data::DateTime(dt) => {
                        let v = dt.as_f64();
                        Cell::Date(v, v.fract() != 0.0)
                    }
                    Data::DateTimeIso(s) | Data::DurationIso(s) => Cell::Text(s.clone()),
                    Data::Error(e) => Cell::Text(format!("#{e:?}")),
                })
                .collect()
        })
        .collect())
}

/// CSV rows as typed values (for a workbook).
pub fn csv_table(rows: &[Vec<String>], delimiter: char) -> Table {
    rows.iter().map(|r| r.iter().map(|f| csv_cell(f, delimiter == ';')).collect()).collect()
}

/// CSV rows exactly as written (for a CSV): nothing is reformatted.
pub fn text_table(rows: &[Vec<String>]) -> Table {
    rows.iter().map(|r| r.iter().map(|f| if f.is_empty() { Cell::Empty } else { Cell::Text(f.clone()) }).collect()).collect()
}

fn is_blank(row: &[Cell]) -> bool {
    row.iter().all(|c| matches!(c, Cell::Empty) || matches!(c, Cell::Text(t) if t.trim().is_empty()))
}

/// A first row that names columns: all text, at least one name, no name twice.
fn header_of(table: &Table) -> Option<Vec<String>> {
    let row = table.first()?;
    if row.is_empty() || !row.iter().all(|c| matches!(c, Cell::Text(_) | Cell::Empty)) {
        return None;
    }
    let names: Vec<String> = row.iter().map(|c| c.text().trim().to_string()).collect();
    let filled: Vec<&String> = names.iter().filter(|n| !n.is_empty()).collect();
    let distinct: HashSet<String> = filled.iter().map(|n| n.to_lowercase()).collect();
    (!filled.is_empty() && distinct.len() == filled.len()).then_some(names)
}

#[derive(Debug, PartialEq)]
pub enum Stacking {
    /// The same header everywhere: written once.
    SameHeader,
    /// Different headers: columns lined up by name.
    ByName,
    /// No headers: rows one after the other.
    Plain,
}

fn without_blank_rows(tables: &[Table]) -> Vec<Table> {
    tables.iter().map(|t| t.iter().filter(|r| !is_blank(r)).cloned().collect()).collect()
}

/// How `tables` go together: under one header, lined up by column name, or plainly.
pub fn stacking(tables: &[Table]) -> Stacking {
    let tables = without_blank_rows(tables);
    let headers: Vec<Option<Vec<String>>> = tables.iter().map(header_of).collect();
    if tables.is_empty() || headers.iter().any(Option::is_none) {
        return Stacking::Plain;
    }
    let key = |h: &[String]| h.iter().map(|n| n.to_lowercase()).collect::<Vec<_>>();
    let headers: Vec<Vec<String>> = headers.into_iter().flatten().collect();
    if headers.iter().all(|h| key(h) == key(&headers[0])) {
        Stacking::SameHeader
    } else {
        Stacking::ByName
    }
}

/// All tables one under the other. When every table starts with a row of column names, the
/// names are written once and each column goes under its name, wherever it was in its file.
pub fn stack(tables: &[Table]) -> (Table, Stacking) {
    let how = stacking(tables);
    (stack_as(tables, &how), how)
}

/// Stack `tables` the way [`stacking`] decided (possibly on typed copies of them).
pub fn stack_as(tables: &[Table], how: &Stacking) -> Table {
    let tables = without_blank_rows(tables);
    match how {
        Stacking::Plain => tables.concat(),
        Stacking::SameHeader => {
            let mut out: Table = tables.first().and_then(|t| t.first()).cloned().into_iter().collect();
            for t in &tables {
                out.extend(t.iter().skip(1).cloned());
            }
            out
        }
        Stacking::ByName => {
            let headers: Vec<Vec<String>> = tables.iter().map(|t| t.first().map(|r| r.iter().map(|c| c.text().trim().to_string()).collect()).unwrap_or_default()).collect();
            // Columns in order of first appearance.
            let mut columns: Vec<String> = Vec::new();
            for h in &headers {
                for name in h.iter().filter(|n| !n.is_empty()) {
                    if !columns.iter().any(|c| c.eq_ignore_ascii_case(name)) {
                        columns.push(name.clone());
                    }
                }
            }
            let mut out = vec![columns.iter().map(|c| Cell::Text(c.clone())).collect::<Vec<_>>()];
            for (t, h) in tables.iter().zip(&headers) {
                let positions: Vec<Option<usize>> = columns.iter().map(|c| h.iter().position(|n| n.eq_ignore_ascii_case(c))).collect();
                for row in t.iter().skip(1) {
                    out.push(positions.iter().map(|p| p.and_then(|i| row.get(i).cloned()).unwrap_or(Cell::Empty)).collect());
                }
            }
            out
        }
    }
}

pub fn table_to_strings(table: &Table) -> Vec<Vec<String>> {
    table.iter().map(|r| r.iter().map(Cell::text).collect()).collect()
}

// ------------------------------------------------------------------ a plain .xlsx

fn column_name(mut i: usize) -> String {
    let mut name = Vec::new();
    loop {
        name.push(b'A' + (i % 26) as u8);
        if i < 26 {
            break;
        }
        i = i / 26 - 1;
    }
    name.reverse();
    String::from_utf8(name).unwrap()
}

fn xml_text(s: &str) -> String {
    let clean: String = s.chars().filter(|&c| c == '\t' || c == '\n' || c == '\r' || c >= ' ').take(32_767).collect();
    escape(&clean)
}

/// One sheet of values as an Excel workbook, the first row in bold and frozen when it names
/// the columns.
pub fn write_xlsx(path: &Path, sheet: &str, table: &Table, header: bool) -> AppResult<()> {
    let zip_err = |e: zip::result::ZipError| AppError::with_details(ErrorKind::Io, "The workbook could not be written.", e.to_string());
    let mut data = String::new();
    for (r, row) in table.iter().enumerate() {
        data.push_str(&format!("<row r=\"{}\">", r + 1));
        for (c, cell) in row.iter().enumerate() {
            let at = format!("{}{}", column_name(c), r + 1);
            let bold = header && r == 0;
            let style = if bold { " s=\"1\"" } else { "" };
            match cell {
                Cell::Empty => {}
                Cell::Text(t) => data.push_str(&format!("<c r=\"{at}\" t=\"inlineStr\"{style}><is><t xml:space=\"preserve\">{}</t></is></c>", xml_text(t))),
                Cell::Number(n) if n.is_finite() => data.push_str(&format!("<c r=\"{at}\"{style}><v>{n}</v></c>")),
                Cell::Number(_) => {}
                Cell::Bool(b) => data.push_str(&format!("<c r=\"{at}\" t=\"b\"{style}><v>{}</v></c>", u8::from(*b))),
                Cell::Date(d, time) => data.push_str(&format!("<c r=\"{at}\" s=\"{}\"><v>{d}</v></c>", if *time { 3 } else { 2 })),
            }
        }
        data.push_str("</row>");
    }
    let pane = if header && table.len() > 1 {
        r#"<pane ySplit="1" topLeftCell="A2" activePane="bottomLeft" state="frozen"/>"#
    } else {
        ""
    };
    let main = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
    let worksheet = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><worksheet xmlns="{main}"><sheetViews><sheetView workbookViewId="0">{pane}</sheetView></sheetViews><sheetData>{data}</sheetData></worksheet>"#
    );
    let files: Vec<(&str, String)> = vec![
        ("[Content_Types].xml", r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/></Types>"#.to_string()),
        ("_rels/.rels", r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#.to_string()),
        ("xl/workbook.xml", format!(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><workbook xmlns="{main}" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="{}" sheetId="1" r:id="rId1"/></sheets></workbook>"#, escape(&clean_sheet_name(sheet)))),
        ("xl/_rels/workbook.xml.rels", r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/></Relationships>"#.to_string()),
        ("xl/styles.xml", format!(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><styleSheet xmlns="{main}"><fonts count="2"><font><sz val="12"/><name val="Calibri"/></font><font><b/><sz val="12"/><name val="Calibri"/></font></fonts><fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills><borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders><cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs><cellXfs count="4"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/><xf numFmtId="0" fontId="1" fillId="0" borderId="0" xfId="0" applyFont="1"/><xf numFmtId="14" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/><xf numFmtId="22" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/></cellXfs><cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles></styleSheet>"#)),
        ("xl/worksheets/sheet1.xml", worksheet),
    ];
    let mut writer = zip::ZipWriter::new(std::fs::File::create(path)?);
    for (name, body) in files {
        writer.start_file(name, zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated)).map_err(zip_err)?;
        writer.write_all(body.as_bytes())?;
    }
    writer.finish().map_err(zip_err)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOOK: &str = r#"<office:document><office:font-face-decls><style:font-face style:name="Arial"/></office:font-face-decls><office:styles><style:style style:name="Default" style:family="table-cell"/></office:styles><office:automatic-styles><style:style style:name="ce1" style:family="table-cell" style:data-style-name="N1"/><number:number-style style:name="N1"/><style:style style:name="ta1" style:family="table" style:master-page-name="Default"/></office:automatic-styles><office:master-styles><style:master-page style:name="Default"/></office:master-styles><office:body><office:spreadsheet><table:table table:name="Sheet1" table:style-name="ta1"><table:table-row><table:table-cell table:style-name="ce1" table:formula="of:=[.A1]+[$Sheet1.B2]+['Other'.C3]"/></table:table-row></table:table><table:named-expressions/></office:spreadsheet></office:body></office:document>"#;

    #[test]
    fn the_xml_scanner_finds_top_level_elements() {
        let inner = r#"<a x=">"><b/></a><c/><!-- note --><d>t</d>"#;
        let names: Vec<&str> = children(inner).iter().map(|&(s, e)| element_name(&inner[s..e])).collect();
        assert_eq!(names, vec!["a", "c", "d"]);
        assert_eq!(section("<r><x:y>in</x:y></r>", "x:y"), Some((8, 10)));
        assert!(section("<r><x:yz>in</x:yz></r>", "x:y").is_none());
    }

    #[test]
    fn books_merge_with_their_own_style_names_and_sheet_references() {
        let books = vec![Book { xml: BOOK.to_string(), label: "Sales".into() }, Book { xml: BOOK.to_string(), label: "Costs".into() }];
        let (xml, report) = merge_books(&books).unwrap();
        assert_eq!(report.sheets, 2);
        assert_eq!(sheet_names(&xml), vec!["Sales", "Costs"]);
        // The second book's automatic styles were renamed, and so were its references to them.
        assert!(xml.contains(r#"style:name="ce1_m1""#) && xml.contains(r#"table:style-name="ce1_m1""#));
        assert!(xml.contains(r#"style:data-style-name="N1_m1""#));
        // Its page style "Default" was renamed; the identical cell style "Default" is shared.
        assert!(xml.contains(r#"style:master-page-name="Default_m1""#));
        assert_eq!(xml.matches(r#"<style:style style:name="Default""#).count(), 1);
        // Formulas follow the renamed sheets; other references stay.
        assert!(xml.contains("[$'Sales'.B2]") && xml.contains("[$'Costs'.B2]"));
        assert!(xml.contains("['Other'.C3]"));
        assert_eq!(xml.matches("<style:font-face ").count(), 1);
    }

    #[test]
    fn one_sheet_can_be_kept_alone() {
        let books = vec![Book { xml: BOOK.to_string(), label: "A".into() }, Book { xml: BOOK.to_string(), label: "B".into() }];
        let (xml, _) = merge_books(&books).unwrap();
        let second = only_sheet(&xml, 1).unwrap();
        assert_eq!(sheet_names(&second), vec!["B"]);
        assert!(only_sheet(&xml, 5).is_none());
    }

    #[test]
    fn sheet_names_are_made_valid_and_unique() {
        assert_eq!(clean_sheet_name("Q1/Q2: [draft]?"), "Q1-Q2- -draft--");
        assert_eq!(clean_sheet_name("'quoted'"), "quoted");
        assert_eq!(clean_sheet_name(&"x".repeat(40)).len(), 31);
        let mut taken = HashSet::new();
        assert_eq!(unique_sheet_name("Data", &mut taken), "Data");
        assert_eq!(unique_sheet_name("data", &mut taken), "data (2)");
    }

    #[test]
    fn csv_parsing_handles_quotes_and_separators() {
        let rows = parse_csv("a,\"b,c\",\"d \"\"e\"\"\"\n1,2,\"multi\nline\"\r\n", ',');
        assert_eq!(rows, vec![vec!["a", "b,c", "d \"e\""], vec!["1", "2", "multi\nline"]]);
        assert_eq!(sniff_delimiter("x;y;z\n1;2;3", "csv"), ';');
        assert_eq!(sniff_delimiter("x\ty", "csv"), '\t');
        assert_eq!(sniff_delimiter("whatever", "tsv"), '\t');
        let again = parse_csv(&write_csv(&rows, ',', false), ',');
        assert_eq!(again, rows);
    }

    #[test]
    fn numbers_stay_text_when_they_are_codes() {
        assert_eq!(csv_cell("42", false), Cell::Number(42.0));
        assert_eq!(csv_cell("-3.5", false), Cell::Number(-3.5));
        assert_eq!(csv_cell("007", false), Cell::Text("007".into()));
        assert_eq!(csv_cell("12345678901234567890", false), Cell::Text("12345678901234567890".into()));
        assert_eq!(csv_cell("1,5", true), Cell::Number(1.5));
        assert_eq!(csv_cell("1,5", false), Cell::Text("1,5".into()));
    }

    #[test]
    fn tables_stack_under_one_header() {
        let a = csv_table(&parse_csv("Name,Amount\nAna,10\n", ','), ',');
        let b = csv_table(&parse_csv("name,amount\nEva,30\n\n", ','), ',');
        let (t, how) = stack(&[a.clone(), b]);
        assert_eq!(how, Stacking::SameHeader);
        assert_eq!(table_to_strings(&t), vec![vec!["Name", "Amount"], vec!["Ana", "10"], vec!["Eva", "30"]]);

        let c = csv_table(&parse_csv("Amount,City\n5,Lima\n", ','), ',');
        let (t, how) = stack(&[a, c]);
        assert_eq!(how, Stacking::ByName);
        assert_eq!(table_to_strings(&t), vec![vec!["Name", "Amount", "City"], vec!["Ana", "10", ""], vec!["", "5", "Lima"]]);

        // CSV to CSV keeps every value exactly as written.
        let raw = [text_table(&parse_csv("Name;Price\nCafé;1,50\n", ';')), text_table(&parse_csv("Name;Price\nTé;2,00\n", ';'))];
        let typed = [csv_table(&parse_csv("Name;Price\nCafé;1,50\n", ';'), ';'), csv_table(&parse_csv("Name;Price\nTé;2,00\n", ';'), ';')];
        let how = stacking(&typed);
        assert_eq!(how, Stacking::SameHeader);
        assert_eq!(table_to_strings(&stack_as(&raw, &how)), vec![vec!["Name", "Price"], vec!["Café", "1,50"], vec!["Té", "2,00"]]);

        let plain = csv_table(&parse_csv("1,2\n3,4\n", ','), ',');
        assert_eq!(stack(&[plain.clone(), plain]).1, Stacking::Plain);
    }

    #[test]
    fn excel_dates_and_columns() {
        assert_eq!(format_date(45000.0), "2023-03-15");
        assert_eq!(format_date(45000.5), "2023-03-15 12:00:00");
        assert_eq!(column_name(0), "A");
        assert_eq!(column_name(25), "Z");
        assert_eq!(column_name(26), "AA");
        assert_eq!(column_name(701), "ZZ");
        assert_eq!(column_name(702), "AAA");
    }

    #[test]
    fn a_written_workbook_reads_back() {
        let dir = std::env::temp_dir().join(format!("toolbox-xlsx-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.xlsx");
        let table = vec![vec![Cell::Text("Name".into()), Cell::Text("When".into())], vec![Cell::Text("A & <b>".into()), Cell::Date(45000.0, false)], vec![Cell::Number(1.5), Cell::Bool(true)]];
        write_xlsx(&path, "Stacked", &table, true).unwrap();
        let back = read_first_sheet(&path).unwrap();
        assert_eq!(back[1][0], Cell::Text("A & <b>".into()));
        assert_eq!(back[2][0], Cell::Number(1.5));
        assert_eq!(back[2][1], Cell::Bool(true));
        std::fs::remove_dir_all(dir).ok();
    }
}
