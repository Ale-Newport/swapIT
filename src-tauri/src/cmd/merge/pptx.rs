//! PowerPoint decks merged and split at the level of their parts, the way PowerPoint's own
//! "Reuse slides → keep source formatting" does it: every slide is copied with everything it
//! points at (its layout and master, theme, pictures, video, charts, SmartArt, speaker notes), so
//! each slide looks exactly as it did. Two decks made from the same template share one master
//! instead of carrying two copies of it.
//!
//! A `.pptx` is a zip of XML "parts" tied together by relationship files; the work here is
//! copying a graph of parts under fresh names and registering the new slides and masters in
//! `presentation.xml`. Nothing is re-rendered, so nothing is lost on the way.

use crate::error::{AppError, AppResult, ErrorKind};
use once_cell::sync::Lazy;
use regex::Regex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const CT_PRESENTATION: &str = "application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml";
const CT_SLIDE_MASTER: &str = "application/vnd.openxmlformats-officedocument.presentationml.slideMaster+xml";
const REL_BASE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/";

// ------------------------------------------------------------------ package

/// Every part of an Office file, in memory, plus its content types.
#[derive(Clone)]
pub struct Package {
    parts: BTreeMap<String, Vec<u8>>,
    types: Types,
}

fn not_office(path: &Path, detail: impl ToString) -> AppError {
    AppError::with_details(
        ErrorKind::InvalidInput,
        format!("“{}” could not be read as a PowerPoint file — it may be damaged or password protected.", crate::paths::display_name(path)),
        detail.to_string(),
    )
}

/// Pictures, video and sound are compressed already; deflating them again only costs time.
fn already_compressed(name: &str) -> bool {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "gif" | "mp4" | "m4v" | "mov" | "m4a" | "mp3" | "aac" | "wmv" | "avi" | "webm" | "zip")
}

impl Package {
    pub fn open(path: &Path) -> AppResult<Self> {
        let file = std::fs::File::open(path)?;
        let mut zip = zip::ZipArchive::new(file).map_err(|e| not_office(path, e))?;
        let mut parts = BTreeMap::new();
        for i in 0..zip.len() {
            let mut entry = zip.by_index(i).map_err(|e| not_office(path, e))?;
            if entry.is_dir() {
                continue;
            }
            let name = entry.name().map_err(|e| not_office(path, e))?.to_string();
            let mut buf = Vec::with_capacity(entry.size() as usize);
            entry.read_to_end(&mut buf)?;
            parts.insert(name, buf);
        }
        let types = parts
            .get("[Content_Types].xml")
            .map(|b| Types::parse(&String::from_utf8_lossy(b)))
            .ok_or_else(|| not_office(path, "no [Content_Types].xml"))?;
        Ok(Self { parts, types })
    }

    pub fn save(&self, path: &Path) -> AppResult<()> {
        let write_err = |e: zip::result::ZipError| AppError::with_details(ErrorKind::Io, "The presentation could not be written.", e.to_string());
        let mut writer = zip::ZipWriter::new(std::fs::File::create(path)?);
        let entry = |writer: &mut zip::ZipWriter<std::fs::File>, name: &str, bytes: &[u8]| -> AppResult<()> {
            let method = if already_compressed(name) { zip::CompressionMethod::Stored } else { zip::CompressionMethod::Deflated };
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(method)
                .large_file(bytes.len() as u64 >= u32::MAX as u64);
            writer.start_file(name, options).map_err(write_err)?;
            writer.write_all(bytes)?;
            Ok(())
        };
        // Office expects the content types first.
        entry(&mut writer, "[Content_Types].xml", self.types.to_xml().as_bytes())?;
        for (name, bytes) in &self.parts {
            if name != "[Content_Types].xml" {
                entry(&mut writer, name, bytes)?;
            }
        }
        writer.finish().map_err(write_err)?;
        Ok(())
    }

    fn text(&self, part: &str) -> AppResult<String> {
        self.parts
            .get(part)
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .ok_or_else(|| AppError::with_details(ErrorKind::InvalidInput, "The presentation is incomplete.", format!("missing part {part}")))
    }

    fn put(&mut self, part: &str, text: String) {
        self.parts.insert(part.to_string(), text.into_bytes());
    }

    fn rels(&self, part: &str) -> Vec<Rel> {
        self.parts.get(&rels_path(part)).map(|b| parse_rels(&String::from_utf8_lossy(b))).unwrap_or_default()
    }

    fn set_rels(&mut self, part: &str, rels: &[Rel]) {
        self.put(&rels_path(part), write_rels(rels));
    }

    /// The main part (`ppt/presentation.xml`), from the package's root relationships.
    fn main_part(&self) -> AppResult<String> {
        self.rels("")
            .into_iter()
            .find(|r| r.kind() == "officeDocument" && !r.external)
            .map(|r| resolve("", &r.target))
            .filter(|p| self.parts.contains_key(p))
            .ok_or_else(|| AppError::new(ErrorKind::InvalidInput, "This file is not a PowerPoint presentation."))
    }

    /// A name for a new part next to `wanted`, numbered like PowerPoint numbers its parts
    /// (`slide12.xml`, `image31.png`).
    fn free_name(&self, wanted: &str) -> String {
        if !self.parts.contains_key(wanted) {
            return wanted.to_string();
        }
        let (dir, file) = wanted.rsplit_once('/').map(|(d, f)| (format!("{d}/"), f)).unwrap_or((String::new(), wanted));
        let (stem, ext) = file.rsplit_once('.').map(|(s, e)| (s, format!(".{e}"))).unwrap_or((file, String::new()));
        let base = stem.trim_end_matches(|c: char| c.is_ascii_digit());
        let mut n = 1;
        loop {
            let candidate = format!("{dir}{base}{n}{ext}");
            if !self.parts.contains_key(&candidate) {
                return candidate;
            }
            n += 1;
        }
    }

    /// Drop every part nothing points at any more (and its content type).
    fn collect_garbage(&mut self) {
        let mut keep: HashSet<String> = HashSet::new();
        let mut stack: Vec<String> = self.rels("").iter().filter(|r| !r.external).map(|r| resolve("", &r.target)).collect();
        while let Some(part) = stack.pop() {
            if !self.parts.contains_key(&part) || !keep.insert(part.clone()) {
                continue;
            }
            stack.extend(self.rels(&part).iter().filter(|r| !r.external).map(|r| resolve(&part, &r.target)));
        }
        let doomed: Vec<String> = self
            .parts
            .keys()
            .filter(|name| {
                if name.as_str() == "[Content_Types].xml" || name.as_str() == "_rels/.rels" {
                    return false;
                }
                match rels_owner(name) {
                    Some(owner) => !keep.contains(&owner),
                    None => !keep.contains(*name),
                }
            })
            .cloned()
            .collect();
        for name in doomed {
            self.parts.remove(&name);
            self.types.remove_override(&name);
        }
    }
}

// ------------------------------------------------------------------ content types

#[derive(Clone, Default)]
struct Types {
    defaults: Vec<(String, String)>,
    overrides: Vec<(String, String)>,
}

static ATTR: Lazy<Regex> = Lazy::new(|| Regex::new(r#"([\w:.-]+)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap());

fn attrs(tag: &str) -> HashMap<String, String> {
    ATTR.captures_iter(tag)
        .map(|c| (c[1].to_string(), unescape(c.get(2).or(c.get(3)).map(|m| m.as_str()).unwrap_or(""))))
        .collect()
}

fn unescape(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&apos;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

pub(super) fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

impl Types {
    fn parse(xml: &str) -> Self {
        static DEFAULT: Lazy<Regex> = Lazy::new(|| Regex::new(r"<Default\b[^>]*>").unwrap());
        static OVERRIDE: Lazy<Regex> = Lazy::new(|| Regex::new(r"<Override\b[^>]*>").unwrap());
        let defaults = DEFAULT
            .find_iter(xml)
            .filter_map(|m| {
                let a = attrs(m.as_str());
                Some((a.get("Extension")?.to_ascii_lowercase(), a.get("ContentType")?.clone()))
            })
            .collect();
        let overrides = OVERRIDE
            .find_iter(xml)
            .filter_map(|m| {
                let a = attrs(m.as_str());
                Some((a.get("PartName")?.trim_start_matches('/').to_string(), a.get("ContentType")?.clone()))
            })
            .collect();
        Self { defaults, overrides }
    }

    fn to_xml(&self) -> String {
        let mut out = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">",
        );
        for (ext, ct) in &self.defaults {
            out.push_str(&format!("<Default Extension=\"{}\" ContentType=\"{}\"/>", escape(ext), escape(ct)));
        }
        for (part, ct) in &self.overrides {
            out.push_str(&format!("<Override PartName=\"/{}\" ContentType=\"{}\"/>", escape(part), escape(ct)));
        }
        out.push_str("</Types>");
        out
    }

    fn override_for(&self, part: &str) -> Option<&str> {
        self.overrides.iter().find(|(p, _)| p.eq_ignore_ascii_case(part)).map(|(_, c)| c.as_str())
    }

    fn default_for(&self, ext: &str) -> Option<&str> {
        self.defaults.iter().find(|(e, _)| e.eq_ignore_ascii_case(ext)).map(|(_, c)| c.as_str())
    }

    fn content_type(&self, part: &str) -> Option<&str> {
        self.override_for(part).or_else(|| self.default_for(part.rsplit('.').next().unwrap_or("")))
    }

    fn set_override(&mut self, part: &str, ct: &str) {
        self.remove_override(part);
        self.overrides.push((part.to_string(), ct.to_string()));
    }

    fn remove_override(&mut self, part: &str) {
        self.overrides.retain(|(p, _)| !p.eq_ignore_ascii_case(part));
    }

    /// Give `part` (copied from `from`) the content type it had there.
    fn adopt(&mut self, part: &str, from: &Types, from_part: &str) {
        if let Some(ct) = from.override_for(from_part) {
            self.set_override(part, ct);
            return;
        }
        let ext = part.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        let Some(ct) = from.default_for(&ext) else { return };
        match self.default_for(&ext) {
            Some(mine) if mine == ct => {}
            Some(_) => self.set_override(part, ct),
            None => self.defaults.push((ext, ct.to_string())),
        }
    }
}

// ------------------------------------------------------------------ relationships

#[derive(Clone, Debug)]
struct Rel {
    id: String,
    kind_uri: String,
    target: String,
    external: bool,
}

impl Rel {
    /// `slideLayout`, `image`, `notesSlide`…: the last segment of the relationship type.
    fn kind(&self) -> &str {
        self.kind_uri.rsplit('/').next().unwrap_or("")
    }
}

/// `ppt/slides/slide1.xml` → `ppt/slides/_rels/slide1.xml.rels`; the package itself → `_rels/.rels`.
fn rels_path(part: &str) -> String {
    match part.rsplit_once('/') {
        Some((dir, file)) => format!("{dir}/_rels/{file}.rels"),
        None => format!("_rels/{part}.rels"),
    }
}

/// The part a `.rels` file belongs to.
fn rels_owner(name: &str) -> Option<String> {
    let file = name.strip_suffix(".rels")?;
    let (dir, file) = file.rsplit_once("_rels/")?;
    Some(format!("{dir}{file}"))
}

fn parse_rels(xml: &str) -> Vec<Rel> {
    static REL: Lazy<Regex> = Lazy::new(|| Regex::new(r"<Relationship\b[^>]*>").unwrap());
    REL.find_iter(xml)
        .filter_map(|m| {
            let a = attrs(m.as_str());
            Some(Rel {
                id: a.get("Id")?.clone(),
                kind_uri: a.get("Type")?.clone(),
                target: a.get("Target")?.clone(),
                external: a.get("TargetMode").is_some_and(|m| m == "External"),
            })
        })
        .collect()
}

fn write_rels(rels: &[Rel]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">",
    );
    for r in rels {
        out.push_str(&format!(
            "<Relationship Id=\"{}\" Type=\"{}\" Target=\"{}\"{}/>",
            escape(&r.id),
            escape(&r.kind_uri),
            escape(&r.target),
            if r.external { " TargetMode=\"External\"" } else { "" }
        ));
    }
    out.push_str("</Relationships>");
    out
}

fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Some(v) = std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The part a relationship of `base` points at.
fn resolve(base: &str, target: &str) -> String {
    let target = percent_decode(target.split('#').next().unwrap_or(target));
    let mut segments: Vec<&str> = if let Some(abs) = target.strip_prefix('/') {
        return normalize(abs.split('/').collect());
    } else {
        base.rsplit_once('/').map(|(dir, _)| dir.split('/').collect()).unwrap_or_default()
    };
    segments.extend(target.split('/'));
    normalize(segments)
}

fn normalize(segments: Vec<&str>) -> String {
    let mut out: Vec<&str> = Vec::new();
    for s in segments {
        match s {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out.join("/")
}

/// How `from` refers to `to` in its relationships.
fn relative(from: &str, to: &str) -> String {
    let from_dir: Vec<&str> = from.rsplit_once('/').map(|(d, _)| d.split('/').collect()).unwrap_or_default();
    let to_parts: Vec<&str> = to.split('/').collect();
    let common = from_dir.iter().zip(&to_parts).take_while(|(a, b)| a == b).count();
    let mut out: Vec<String> = vec!["..".to_string(); from_dir.len() - common];
    out.extend(to_parts[common..].iter().map(|s| s.to_string()));
    out.join("/")
}

fn next_rel_id(rels: &[Rel]) -> String {
    let taken: HashSet<&str> = rels.iter().map(|r| r.id.as_str()).collect();
    let mut n = rels.iter().filter_map(|r| r.id.strip_prefix("rId")?.parse::<u32>().ok()).max().unwrap_or(0) + 1;
    while taken.contains(format!("rId{n}").as_str()) {
        n += 1;
    }
    format!("rId{n}")
}

/// The full relationship type for `kind`, in the namespace the package already uses (Strict
/// OOXML files use another one).
fn rel_type(rels: &[Rel], kind: &str) -> String {
    rels.iter()
        .find_map(|r| r.kind_uri.rsplit_once('/').map(|(base, _)| format!("{base}/{kind}")))
        .unwrap_or_else(|| format!("{REL_BASE}{kind}"))
}

// ------------------------------------------------------------------ presentation.xml

/// The `p:` prefix the presentation uses (it always is `p`, but nothing requires it).
fn prefix(xml: &str) -> String {
    static ROOT: Lazy<Regex> = Lazy::new(|| Regex::new(r"<(?:(\w+):)?presentation\b").unwrap());
    ROOT.captures(xml).and_then(|c| c.get(1)).map(|m| m.as_str().to_string()).unwrap_or_default()
}

fn q(pfx: &str, name: &str) -> String {
    if pfx.is_empty() {
        name.to_string()
    } else {
        format!("{pfx}:{name}")
    }
}

/// The inner text of `<p:name>…</p:name>`, as a byte range of `xml`.
fn block(xml: &str, pfx: &str, name: &str) -> Option<(usize, usize)> {
    let open = format!("<{}", q(pfx, name));
    let close = format!("</{}>", q(pfx, name));
    let mut from = 0;
    while let Some(at) = xml[from..].find(&open).map(|i| i + from) {
        let rest = &xml[at + open.len()..];
        // `<p:sldIdLst>` but not `<p:sldIdLstX…`.
        if rest.starts_with('>') || rest.starts_with(' ') || rest.starts_with('/') {
            let tag_end = at + xml[at..].find('>')?;
            if xml[..tag_end].ends_with('/') {
                return Some((tag_end + 1, tag_end + 1)); // `<p:sldIdLst/>`: empty
            }
            let end = tag_end + 1 + xml[tag_end + 1..].find(&close)?;
            return Some((tag_end + 1, end));
        }
        from = at + open.len();
    }
    None
}

/// `(id, r:id)` of every `<p:sldId>` / `<p:sldMasterId>` inside a list.
fn entries(inner: &str, pfx: &str, element: &str) -> Vec<(u64, String)> {
    let re = Regex::new(&format!(r"<{}\b[^>]*>", regex::escape(&q(pfx, element)))).unwrap();
    re.find_iter(inner)
        .map(|m| {
            let a = attrs(m.as_str());
            let id = a.get("id").and_then(|v| v.parse().ok()).unwrap_or(0);
            let rid = a.iter().find(|(k, _)| k.ends_with(":id")).map(|(_, v)| v.clone()).unwrap_or_default();
            (id, rid)
        })
        .collect()
}

/// Put `items` at the end of list `name`, creating the list after the first of `after` that
/// exists when there is none.
fn append_to_list(xml: &mut String, pfx: &str, name: &str, items: &str, after: &[&str]) {
    let tag = q(pfx, name);
    if let Some((start, end)) = block(xml, pfx, name) {
        if start == end && xml[..start].ends_with("/>") {
            // `<p:sldIdLst/>` → `<p:sldIdLst>items</p:sldIdLst>`
            let open_at = xml[..start].rfind('<').unwrap_or(start);
            xml.replace_range(open_at..start, &format!("<{tag}>{items}</{tag}>"));
        } else {
            xml.insert_str(end, items);
        }
        return;
    }
    for anchor in after {
        let close = format!("</{}>", q(pfx, anchor));
        if let Some(at) = xml.find(&close) {
            xml.insert_str(at + close.len(), &format!("<{tag}>{items}</{tag}>"));
            return;
        }
    }
}

fn slide_size(xml: &str, pfx: &str) -> Option<(u64, u64)> {
    let re = Regex::new(&format!(r"<{}\b[^>]*>", regex::escape(&q(pfx, "sldSz")))).unwrap();
    let a = attrs(re.find(xml)?.as_str());
    Some((a.get("cx")?.parse().ok()?, a.get("cy")?.parse().ok()?))
}

// ------------------------------------------------------------------ deck

struct Deck {
    main: String,
    xml: String,
    rels: Vec<Rel>,
    pfx: String,
}

impl Deck {
    fn read(pkg: &Package) -> AppResult<Self> {
        let main = pkg.main_part()?;
        let xml = pkg.text(&main)?;
        let rels = pkg.rels(&main);
        let pfx = prefix(&xml);
        Ok(Self { main, xml, rels, pfx })
    }

    fn target(&self, rid: &str) -> Option<String> {
        self.rels.iter().find(|r| r.id == rid && !r.external).map(|r| resolve(&self.main, &r.target))
    }

    /// The slides in show order: `(sldId id, r:id, part)`.
    fn slides(&self) -> Vec<(u64, String, String)> {
        let Some((s, e)) = block(&self.xml, &self.pfx, "sldIdLst") else { return Vec::new() };
        entries(&self.xml[s..e], &self.pfx, "sldId")
            .into_iter()
            .filter_map(|(id, rid)| Some((id, rid.clone(), self.target(&rid)?)))
            .collect()
    }

    fn masters(&self) -> Vec<String> {
        let Some((s, e)) = block(&self.xml, &self.pfx, "sldMasterIdLst") else { return Vec::new() };
        entries(&self.xml[s..e], &self.pfx, "sldMasterId").into_iter().filter_map(|(_, rid)| self.target(&rid)).collect()
    }

    fn notes_master(&self) -> Option<String> {
        self.rels.iter().find(|r| r.kind() == "notesMaster" && !r.external).map(|r| resolve(&self.main, &r.target))
    }

    fn add_rel(&mut self, kind: &str, part: &str) -> String {
        let id = next_rel_id(&self.rels);
        let kind_uri = rel_type(&self.rels, kind);
        self.rels.push(Rel { id: id.clone(), kind_uri, target: relative(&self.main, part), external: false });
        id
    }

    fn store(self, pkg: &mut Package) {
        pkg.set_rels(&self.main, &self.rels);
        pkg.put(&self.main, self.xml);
    }
}

/// A presentation saved as a show (`.ppsx`), template (`.potx`) or with macros (`.pptm`) becomes
/// a plain presentation: that is what a `.pptx` must declare, and macros cannot live in one.
fn make_plain(pkg: &mut Package) -> AppResult<()> {
    let main = pkg.main_part()?;
    pkg.types.set_override(&main, CT_PRESENTATION);
    let mut rels = pkg.rels(&main);
    let macros: Vec<String> = rels.iter().filter(|r| r.kind() == "vbaProject" && !r.external).map(|r| resolve(&main, &r.target)).collect();
    if !macros.is_empty() {
        rels.retain(|r| r.kind() != "vbaProject");
        pkg.set_rels(&main, &rels);
        pkg.collect_garbage();
    }
    Ok(())
}

// ------------------------------------------------------------------ copying parts

/// Copies parts of `src` into `out` under fresh names, following their relationships.
struct Copier<'a> {
    src: &'a Package,
    out: &'a mut Package,
    /// Source part → part in `out`.
    map: HashMap<String, String>,
    /// Parts created by this copy, in creation order.
    created: Vec<String>,
    notes_master: Option<String>,
    new_notes_master: Option<String>,
    dropped_comments: bool,
}

impl Copier<'_> {
    fn reserve(&mut self, src_part: &str) -> String {
        let name = self.out.free_name(src_part);
        // Hold the name so the next free_name does not hand it out again.
        self.out.parts.insert(name.clone(), Vec::new());
        self.map.insert(src_part.to_string(), name.clone());
        self.created.push(name.clone());
        name
    }

    fn copy(&mut self, src_part: &str) -> AppResult<String> {
        if let Some(done) = self.map.get(src_part) {
            return Ok(done.clone());
        }
        let name = self.reserve(src_part);
        self.fill(src_part, &name)?;
        Ok(name)
    }

    fn fill(&mut self, src_part: &str, name: &str) -> AppResult<()> {
        let bytes = self.src.parts.get(src_part).cloned().unwrap_or_default();
        self.out.parts.insert(name.to_string(), bytes);
        self.out.types.adopt(name, &self.src.types, src_part);
        let rels = self.src.rels(src_part);
        if rels.is_empty() {
            return Ok(());
        }
        let mut copied = Vec::with_capacity(rels.len());
        for rel in rels {
            if rel.external {
                copied.push(rel);
                continue;
            }
            let target = resolve(src_part, &rel.target);
            if !self.src.parts.contains_key(&target) {
                // Already broken in the source; keep it as it was rather than guess.
                copied.push(rel);
                continue;
            }
            let new_target = match rel.kind() {
                // Comments name their authors in a list that belongs to the whole deck; they are
                // the one thing that does not travel.
                "comments" | "commentAuthors" | "authors" => {
                    self.dropped_comments = true;
                    continue;
                }
                // A deck has one notes master: the notes join the one already there.
                "notesMaster" => match self.notes_master.clone() {
                    Some(existing) => existing,
                    None => {
                        let made = self.copy(&target)?;
                        self.notes_master = Some(made.clone());
                        self.new_notes_master = Some(made.clone());
                        made
                    }
                },
                _ => self.copy(&target)?,
            };
            copied.push(Rel { target: relative(name, &new_target), ..rel });
        }
        self.out.set_rels(name, &copied);
        Ok(())
    }
}

/// What makes a master look the way it does: its own XML, its theme and layouts, and the
/// pictures they use. Two masters with the same signature are the same design.
fn master_signature(pkg: &Package, master: &str) -> Vec<u8> {
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    let feed = |part: &str, hash: &mut sha2::Sha256| {
        hash.update(part.rsplit('/').next().unwrap_or("").split(|c: char| c.is_ascii_digit()).next().unwrap_or("").as_bytes());
        hash.update(pkg.parts.get(part).map(|b| b.as_slice()).unwrap_or(&[]));
    };
    feed(master, &mut hash);
    for rel in pkg.rels(master).iter().filter(|r| !r.external) {
        let target = resolve(master, &rel.target);
        feed(&target, &mut hash);
        if rel.kind() == "slideLayout" {
            for inner in pkg.rels(&target).iter().filter(|r| !r.external && r.kind() != "slideMaster") {
                feed(&resolve(&target, &inner.target), &mut hash);
            }
        }
    }
    hash.finalize().to_vec()
}

fn layouts_of(pkg: &Package, master: &str) -> Vec<String> {
    pkg.rels(master).iter().filter(|r| r.kind() == "slideLayout" && !r.external).map(|r| resolve(master, &r.target)).collect()
}

/// Map each source master that is identical to one already in `out` (and its layouts) onto it.
fn share_identical_masters(src: &Package, src_deck: &Deck, out: &Package, out_deck: &Deck, map: &mut HashMap<String, String>) {
    let mine: Vec<(String, Vec<u8>)> = out_deck.masters().into_iter().map(|m| (m.clone(), master_signature(out, &m))).collect();
    for master in src_deck.masters() {
        let signature = master_signature(src, &master);
        let Some((twin, _)) = mine.iter().find(|(_, s)| *s == signature) else { continue };
        let theirs = layouts_of(src, &master);
        let ours = layouts_of(out, twin);
        if theirs.len() != ours.len() {
            continue;
        }
        map.insert(master.clone(), twin.clone());
        for (a, b) in theirs.iter().zip(&ours) {
            map.insert(a.clone(), b.clone());
        }
    }
}

/// Master and layout ids share one number space above 2³¹ and must all differ.
fn renumber_layouts(xml: &str, next: &mut u64) -> String {
    static LAYOUT_ID: Lazy<Regex> = Lazy::new(|| Regex::new(r#"(<(?:\w+:)?sldLayoutId\b[^>]*?\bid=")(\d+)(")"#).unwrap());
    LAYOUT_ID
        .replace_all(xml, |c: &regex::Captures| {
            let id = *next;
            *next += 1;
            format!("{}{id}{}", &c[1], &c[3])
        })
        .into_owned()
}

fn max_master_or_layout_id(pkg: &Package, deck: &Deck) -> u64 {
    static ID: Lazy<Regex> = Lazy::new(|| Regex::new(r#"<(?:\w+:)?(?:sldMasterId|sldLayoutId)\b[^>]*?\bid="(\d+)""#).unwrap());
    let mut max = 2_147_483_647u64;
    let mut scan = |xml: &str| {
        for c in ID.captures_iter(xml) {
            max = max.max(c[1].parse().unwrap_or(0));
        }
    };
    scan(&deck.xml);
    for master in deck.masters() {
        if let Ok(xml) = pkg.text(&master) {
            scan(&xml);
        }
    }
    max
}

// ------------------------------------------------------------------ merge

/// One deck to add, and the name it goes by (a section title, a note).
pub struct Source {
    pub path: PathBuf,
    pub label: String,
}

#[derive(Debug, Default)]
pub struct MergeReport {
    pub slides: usize,
    pub notes: Vec<String>,
}

fn new_guid() -> String {
    format!("{{{}}}", uuid::Uuid::new_v4().hyphenated().to_string().to_uppercase())
}

/// Add every slide of `src` to the end of `out`.
fn append(out: &mut Package, src: &Package, label: &str, report: &mut MergeReport) -> AppResult<()> {
    let src_deck = Deck::read(src)?;
    let slides = src_deck.slides();
    if slides.is_empty() {
        report.notes.push(format!("“{label}” has no slides"));
        return Ok(());
    }
    let mut deck = Deck::read(out)?;
    if let (Some((aw, ah)), Some((bw, bh))) = (slide_size(&deck.xml, &deck.pfx), slide_size(&src_deck.xml, &src_deck.pfx)) {
        // Different shapes (4:3 next to 16:9): the slides keep their layout but will not fill the page.
        if (aw as f64 / ah.max(1) as f64 - bw as f64 / bh.max(1) as f64).abs() > 0.01 {
            report.notes.push(format!("“{label}” has a different slide size"));
        }
    }

    let mut map = HashMap::new();
    share_identical_masters(src, &src_deck, out, &deck, &mut map);
    let mut next_id = max_master_or_layout_id(out, &deck) + 1;
    let notes_master = deck.notes_master();

    let mut copier = Copier { src, out, map, created: Vec::new(), notes_master, new_notes_master: None, dropped_comments: false };
    // Slides are named first so links between them (and notes back to their slide) find them.
    let names: Vec<String> = slides.iter().map(|(_, _, part)| copier.reserve(part)).collect();
    for ((_, _, part), name) in slides.iter().zip(&names) {
        copier.fill(part, name)?;
    }
    let Copier { created, new_notes_master, dropped_comments, .. } = copier;

    // New masters: registered, with layout ids that clash with nothing.
    let mut master_items = String::new();
    for part in &created {
        if out.types.content_type(part) != Some(CT_SLIDE_MASTER) {
            continue;
        }
        // The master's own id first, then one for each of its layouts.
        let master_id = next_id;
        next_id += 1;
        let xml = renumber_layouts(&out.text(part)?, &mut next_id);
        out.put(part, xml);
        let rid = deck.add_rel("slideMaster", part);
        master_items.push_str(&format!("<{} id=\"{master_id}\" r:id=\"{rid}\"/>", q(&deck.pfx, "sldMasterId")));
    }
    if !master_items.is_empty() {
        append_to_list(&mut deck.xml, &deck.pfx.clone(), "sldMasterIdLst", &master_items, &[]);
    }
    if let Some(notes) = &new_notes_master {
        let rid = deck.add_rel("notesMaster", notes);
        let item = format!("<{} r:id=\"{rid}\"/>", q(&deck.pfx, "notesMasterId"));
        append_to_list(&mut deck.xml, &deck.pfx.clone(), "notesMasterIdLst", &item, &["sldMasterIdLst"]);
    }

    // The slides themselves, after the ones already there.
    let mut slide_id = deck.slides().iter().map(|(id, _, _)| *id).max().unwrap_or(255).max(255);
    let mut items = String::new();
    let mut ids = Vec::new();
    for name in &names {
        slide_id += 1;
        let rid = deck.add_rel("slide", name);
        items.push_str(&format!("<{} id=\"{slide_id}\" r:id=\"{rid}\"/>", q(&deck.pfx, "sldId")));
        ids.push(slide_id);
    }
    let pfx = deck.pfx.clone();
    append_to_list(&mut deck.xml, &pfx, "sldIdLst", &items, &["handoutMasterIdLst", "notesMasterIdLst", "sldMasterIdLst"]);

    // A deck organised in sections gets one more, named after the file the slides came from.
    static SECTIONS: Lazy<Regex> = Lazy::new(|| Regex::new(r"</(\w+):sectionLst>").unwrap());
    if let Some(c) = SECTIONS.captures(&deck.xml) {
        let (at, sp) = (c.get(0).unwrap().start(), c[1].to_string());
        let list: String = ids.iter().map(|id| format!("<{sp}:sldId id=\"{id}\"/>")).collect();
        let section = format!("<{sp}:section name=\"{}\" id=\"{}\"><{sp}:sldIdLst>{list}</{sp}:sldIdLst></{sp}:section>", escape(label), new_guid());
        deck.xml.insert_str(at, &section);
    }
    deck.store(out);

    report.slides += names.len();
    if dropped_comments {
        report.notes.push(format!("comments in “{label}” were left out"));
    }
    Ok(())
}

/// Merge `first` and then every source into `dest`, slides in order.
pub fn merge(first: &Path, rest: &[Source], dest: &Path) -> AppResult<MergeReport> {
    let mut out = Package::open(first)?;
    make_plain(&mut out)?;
    let mut report = MergeReport { slides: Deck::read(&out)?.slides().len(), notes: Vec::new() };
    for source in rest {
        let src = Package::open(&source.path)?;
        append(&mut out, &src, &source.label, &mut report)?;
    }
    out.save(dest)?;
    Ok(report)
}

// ------------------------------------------------------------------ split

/// Every slide of `file` as a deck of its own, in `dir`, named `<stem> slide 01.pptx`…
pub fn split(file: &Path, dir: &Path, stem: &str) -> AppResult<Vec<PathBuf>> {
    let mut base = Package::open(file)?;
    make_plain(&mut base)?;
    let deck = Deck::read(&base)?;
    let slides = deck.slides();
    if slides.len() < 2 {
        return Err(AppError::new(ErrorKind::InvalidInput, format!("“{}” has a single slide — there is nothing to split.", crate::paths::display_name(file))));
    }
    let width = slides.len().to_string().len();
    let pfx = deck.pfx.clone();
    let slide_tag = Regex::new(&format!(r"<{}\b[^>]*>", regex::escape(&q(&pfx, "sldId")))).unwrap();
    let custom_shows = Regex::new(&format!(r"(?s)<{0}\b[^>]*/>|<{0}\b[^>]*>.*?</{0}>", regex::escape(&q(&pfx, "custShowLst")))).unwrap();
    static SECTION_SLIDE: Lazy<Regex> = Lazy::new(|| Regex::new(r#"<(\w+):sldId\s+id="(\d+)"\s*/>"#).unwrap());

    let mut made = Vec::new();
    for (i, (keep_id, keep_rid, keep_part)) in slides.iter().enumerate() {
        let mut pkg = base.clone();
        let mut xml = deck.xml.clone();
        if let Some((s, e)) = block(&xml, &pfx, "sldIdLst") {
            let inner = slide_tag
                .find_iter(&xml[s..e])
                .filter(|m| attrs(m.as_str()).iter().any(|(k, v)| k.ends_with(":id") && v == keep_rid))
                .map(|m| m.as_str().to_string())
                .collect::<String>();
            xml.replace_range(s..e, &inner);
        }
        // Custom shows list slides by relationship; the others are gone.
        xml = custom_shows.replace_all(&xml, "").into_owned();
        // Sections keep only this slide.
        xml = SECTION_SLIDE
            .replace_all(&xml, |c: &regex::Captures| {
                if c[1] != pfx && c[2].parse::<u64>().ok() != Some(*keep_id) {
                    String::new()
                } else {
                    c[0].to_string()
                }
            })
            .into_owned();
        let others: HashSet<&str> = slides.iter().filter(|(_, rid, _)| rid != keep_rid).map(|(_, rid, _)| rid.as_str()).collect();
        let rels: Vec<Rel> = deck.rels.iter().filter(|r| !others.contains(r.id.as_str())).cloned().collect();
        pkg.set_rels(&deck.main, &rels);
        pkg.put(&deck.main, xml);

        // A link to a slide that is no longer here points at this slide instead.
        let own = pkg.rels(keep_part);
        if !own.is_empty() {
            let own: Vec<Rel> = own
                .into_iter()
                .map(|r| {
                    if !r.external && r.kind() == "slide" && resolve(keep_part, &r.target) != *keep_part {
                        Rel { target: relative(keep_part, keep_part), ..r }
                    } else {
                        r
                    }
                })
                .collect();
            pkg.set_rels(keep_part, &own);
        }
        pkg.collect_garbage();

        let mut dest = dir.join(format!("{stem} slide {:0width$}.pptx", i + 1));
        let mut n = 2;
        while dest.exists() {
            dest = dir.join(format!("{stem} slide {:0width$} ({n}).pptx", i + 1));
            n += 1;
        }
        pkg.save(&dest)?;
        made.push(dest);
    }
    Ok(made)
}

/// How many slides a deck shows (for tests and notes).
pub fn slide_count(path: &Path) -> AppResult<usize> {
    let pkg = Package::open(path)?;
    Ok(Deck::read(&pkg)?.slides().len())
}

/// How many slide masters a deck has (for tests).
#[cfg(test)]
pub fn master_count(path: &Path) -> usize {
    Package::open(path).ok().and_then(|p| Deck::read(&p).ok()).map(|d| d.masters().len()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relationship_targets_resolve_and_relativise() {
        assert_eq!(resolve("ppt/slides/slide1.xml", "../slideLayouts/slideLayout2.xml"), "ppt/slideLayouts/slideLayout2.xml");
        assert_eq!(resolve("ppt/presentation.xml", "slides/slide1.xml"), "ppt/slides/slide1.xml");
        assert_eq!(resolve("", "ppt/presentation.xml"), "ppt/presentation.xml");
        assert_eq!(resolve("ppt/slides/slide1.xml", "/ppt/media/image%201.png"), "ppt/media/image 1.png");
        assert_eq!(relative("ppt/slides/slide1.xml", "ppt/slideLayouts/slideLayout2.xml"), "../slideLayouts/slideLayout2.xml");
        assert_eq!(relative("ppt/presentation.xml", "ppt/slides/slide9.xml"), "slides/slide9.xml");
        assert_eq!(relative("ppt/slides/slide1.xml", "ppt/slides/slide1.xml"), "slide1.xml");
        assert_eq!(rels_path("ppt/slides/slide1.xml"), "ppt/slides/_rels/slide1.xml.rels");
        assert_eq!(rels_path(""), "_rels/.rels");
        assert_eq!(rels_owner("ppt/slides/_rels/slide1.xml.rels").as_deref(), Some("ppt/slides/slide1.xml"));
    }

    #[test]
    fn new_parts_are_numbered_after_the_existing_ones() {
        let mut parts = BTreeMap::new();
        parts.insert("ppt/slides/slide1.xml".to_string(), Vec::new());
        parts.insert("ppt/slides/slide2.xml".to_string(), Vec::new());
        let pkg = Package { parts, types: Types::default() };
        assert_eq!(pkg.free_name("ppt/slides/slide1.xml"), "ppt/slides/slide3.xml");
        assert_eq!(pkg.free_name("ppt/media/image1.png"), "ppt/media/image1.png");
    }

    #[test]
    fn lists_are_extended_or_created_in_schema_order() {
        let mut xml = r#"<p:presentation><p:sldMasterIdLst><p:sldMasterId id="2147483648" r:id="rId1"/></p:sldMasterIdLst><p:sldSz cx="1" cy="1"/></p:presentation>"#.to_string();
        append_to_list(&mut xml, "p", "sldIdLst", r#"<p:sldId id="256" r:id="rId9"/>"#, &["notesMasterIdLst", "sldMasterIdLst"]);
        assert!(xml.contains(r#"</p:sldMasterIdLst><p:sldIdLst><p:sldId id="256" r:id="rId9"/></p:sldIdLst><p:sldSz"#));
        append_to_list(&mut xml, "p", "sldIdLst", r#"<p:sldId id="257" r:id="rId10"/>"#, &[]);
        let (s, e) = block(&xml, "p", "sldIdLst").unwrap();
        assert_eq!(entries(&xml[s..e], "p", "sldId"), vec![(256, "rId9".to_string()), (257, "rId10".to_string())]);
        let mut empty = r#"<p:presentation><p:sldIdLst/></p:presentation>"#.to_string();
        append_to_list(&mut empty, "p", "sldIdLst", "<x/>", &[]);
        assert_eq!(empty, "<p:presentation><p:sldIdLst><x/></p:sldIdLst></p:presentation>");
    }

    #[test]
    fn layout_ids_are_renumbered_in_order() {
        let xml = r#"<p:sldLayoutIdLst><p:sldLayoutId id="2147483649" r:id="rId1"/><p:sldLayoutId id="2147483650" r:id="rId2"/></p:sldLayoutIdLst>"#;
        let mut next = 3_000_000_000;
        let out = renumber_layouts(xml, &mut next);
        assert!(out.contains(r#"id="3000000000" r:id="rId1""#) && out.contains(r#"id="3000000001" r:id="rId2""#));
        assert_eq!(next, 3_000_000_002);
    }

    #[test]
    fn content_types_round_trip() {
        let xml = r#"<?xml version="1.0"?><Types xmlns="x"><Default Extension="png" ContentType="image/png"/><Override PartName="/ppt/presentation.xml" ContentType="a"/></Types>"#;
        let t = Types::parse(xml);
        assert_eq!(t.content_type("ppt/presentation.xml"), Some("a"));
        assert_eq!(t.content_type("ppt/media/image1.PNG"), Some("image/png"));
        let again = Types::parse(&t.to_xml());
        assert_eq!(again.overrides, t.overrides);
        assert_eq!(again.defaults, t.defaults);
    }
}
