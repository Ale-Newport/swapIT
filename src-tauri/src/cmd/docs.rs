//! The iLovePDF-style document actions the radial menu offers beyond plain conversion:
//! merge Word documents, make a scanned PDF searchable (OCR), archive as PDF/A, repair a damaged
//! PDF, and cut the subject out of a photo. Each one is a recipe over the helpers Toolbox already
//! uses (Pandoc, LibreOffice, Poppler, Tesseract, qpdf, Ghostscript) or over macOS itself
//! (Vision), run with argument vectors and never through a shell.
//!
//! Every recipe is a plain function taking an optional job handle, so the tests below can run it
//! against the real programs; the Tauri commands only add progress and batching around them.

use crate::binaries;
use crate::error::{AppError, AppResult, ErrorKind};
use crate::jobs::{self, JobCtx, JobHandle};
use crate::paths::{self, OutputSpec};
use crate::types::{now_ms, BatchResult, FileResult};
use std::path::{Path, PathBuf};
use tauri::AppHandle;

/// A scratch folder that is removed when it goes out of scope, whatever happened.
pub(crate) struct Work(pub(crate) PathBuf);

impl Work {
    pub(crate) fn new(tag: &str) -> AppResult<Self> {
        let dir = std::env::temp_dir().join(format!("toolbox-{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
    pub(crate) fn join(&self, name: impl AsRef<Path>) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn s(p: &Path) -> String {
    p.to_string_lossy().to_string()
}

fn zip_err(e: zip::result::ZipError) -> AppError {
    AppError::with_details(ErrorKind::InvalidInput, "That Word file could not be opened.", e.to_string())
}

/// Same output spec, with a suffix unless the caller chose a name or a suffix of its own.
fn with_suffix(output: &OutputSpec, suffix: &str) -> OutputSpec {
    let mut spec = output.clone();
    if spec.suffix.is_none() && spec.filename.is_none() && spec.mode != "custom" {
        spec.suffix = Some(suffix.to_string());
    }
    spec
}

/// Run `step` for every file into its destination, collecting results and failures the way
/// every batch command does. `step` returns an optional note for the result.
async fn each_file<F, Fut>(ctx: &JobCtx, files: &[PathBuf], spec: &OutputSpec, ext: &str, mut step: F) -> BatchResult
where
    F: FnMut(PathBuf, PathBuf) -> Fut,
    Fut: std::future::Future<Output = AppResult<Option<String>>>,
{
    let started = now_ms();
    let mut batch = BatchResult::default();
    for (i, f) in files.iter().enumerate() {
        if ctx.is_cancelled() {
            batch.cancelled = true;
            break;
        }
        ctx.emit_item(i, 0.1, f);
        let outcome: AppResult<FileResult> = async {
            let dest = paths::resolve_destination(f, spec, ext)?;
            if dest.is_skipped() {
                return Ok(FileResult::skipped(&dest, f));
            }
            let note = step(f.clone(), dest.path.clone()).await;
            if note.is_err() {
                let _ = std::fs::remove_file(&dest.path);
            }
            let mut r = FileResult::from_source(&dest.path, f, dest.disposition);
            r.note = note?;
            Ok(r)
        }
        .await;
        match outcome {
            Ok(r) => batch.results.push(r),
            Err(e) if e.kind() == ErrorKind::Cancelled => {
                batch.cancelled = true;
                break;
            }
            Err(e) => batch.push_failure(f, e),
        }
    }
    batch.elapsed_ms = now_ms().saturating_sub(started);
    batch
}

// ------------------------------------------------------------------ merge Word documents

/// Formats Pandoc reads well enough to merge without LibreOffice's help.
const PANDOC_READS: &[&str] = &["docx", "odt", "rtf", "md", "markdown", "html", "htm", "epub", "txt"];

/// The `-f` reader for a file Pandoc opens directly.
fn pandoc_reader(ext: &str) -> &'static str {
    match ext {
        "odt" => "odt",
        "rtf" => "rtf",
        "md" | "markdown" | "txt" => "markdown",
        "html" | "htm" => "html",
        "epub" => "epub",
        _ => "docx",
    }
}

/// A Word page break, as raw Office XML Pandoc passes through untouched.
fn page_break() -> serde_json::Value {
    serde_json::json!({ "t": "RawBlock", "c": ["openxml", "<w:p><w:r><w:br w:type=\"page\"/></w:r></w:p>"] })
}

/// One Pandoc document out of several, each starting on a new page. The first one's metadata
/// (title, author) is kept.
pub fn merge_pandoc_json(docs: Vec<serde_json::Value>) -> AppResult<serde_json::Value> {
    let mut docs = docs.into_iter();
    let mut merged = docs.next().ok_or_else(|| AppError::invalid("Nothing to merge."))?;
    let blocks = merged
        .get_mut("blocks")
        .and_then(|b| b.as_array_mut())
        .ok_or_else(|| AppError::internal("Pandoc returned a document without content."))?;
    for doc in docs {
        let more = doc.get("blocks").and_then(|b| b.as_array()).cloned().unwrap_or_default();
        blocks.push(page_break());
        blocks.extend(more);
    }
    Ok(merged)
}

/// The first document as Pandoc's `--reference-doc` (its styles, page size, headers and
/// footers), minus the pictures of its body: Pandoc copies the reference's media into the
/// result, which would store the first document's pictures twice. Pictures used by a header or
/// footer stay.
fn reference_doc(first_docx: &Path, dest: &Path) -> AppResult<()> {
    use std::io::{Read, Write};
    let mut zip = zip::ZipArchive::new(std::fs::File::open(first_docx)?).map_err(zip_err)?;

    let mut keep: Vec<String> = Vec::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(zip_err)?;
        let name = entry.name().map_err(zip_err)?.to_string();
        if name.starts_with("word/_rels/header") || name.starts_with("word/_rels/footer") {
            let mut text = String::new();
            let _ = entry.read_to_string(&mut text);
            for part in text.split("Target=\"").skip(1) {
                if let Some(target) = part.split('"').next() {
                    keep.push(format!("word/{}", target.trim_start_matches('/').trim_start_matches("word/")));
                }
            }
        }
    }

    let mut writer = zip::ZipWriter::new(std::fs::File::create(dest)?);
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(zip_err)?;
        let name = entry.name().map_err(zip_err)?.to_string();
        if name.starts_with("word/media/") && !keep.contains(&name) {
            continue;
        }
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        writer.start_file(name, options).map_err(zip_err)?;
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        writer.write_all(&buf)?;
    }
    writer.finish().map_err(zip_err)?;
    Ok(())
}

/// The merge itself: `files` in order into `dest` (a `.docx`). `progress(i)` is told which input
/// is being read.
pub async fn merge_into(
    job: Option<&JobHandle>,
    pandoc: &Path,
    soffice: Option<&Path>,
    files: &[PathBuf],
    dest: &Path,
    mut progress: impl FnMut(usize),
) -> AppResult<()> {
    let work = Work::new("merge")?;
    let mut docs = Vec::new();
    let mut first_docx: Option<PathBuf> = None;
    for (i, f) in files.iter().enumerate() {
        if let Some(h) = job {
            h.bail_if_cancelled()?;
        }
        progress(i);
        let ext = paths::extension(f);
        // Word files go straight in; the rest is turned into Word first when LibreOffice is
        // there (it keeps more of the layout than Pandoc's own readers), else read directly.
        let (source, reader) = if ext == "docx" {
            (f.clone(), "docx")
        } else if let Some(office) = soffice {
            let dir = work.join(format!("office-{i}"));
            std::fs::create_dir_all(&dir)?;
            (super::pdf::office_convert(job, office, f, "docx", &dir).await?, "docx")
        } else if PANDOC_READS.contains(&ext.as_str()) {
            (f.clone(), pandoc_reader(&ext))
        } else {
            return Err(AppError::new(
                ErrorKind::MissingDependency,
                format!("“{}” needs LibreOffice to be merged: brew install --cask libreoffice", paths::display_name(f)),
            ));
        };
        if reader == "docx" && first_docx.is_none() {
            first_docx = Some(source.clone());
        }
        let json = work.join(format!("{i}.json"));
        let args = vec![
            "-f".to_string(),
            reader.to_string(),
            "-t".into(),
            "json".into(),
            format!("--extract-media={}", s(&work.join(format!("media-{i}")))),
            "-o".into(),
            s(&json),
            s(&source),
        ];
        let out = jobs::run(job, pandoc, &args).await?;
        if !out.ok() {
            return Err(jobs::explain_failure(&format!("Reading “{}”", paths::display_name(f)), &out));
        }
        docs.push(serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(&json)?)?);
    }

    let merged_json = work.join("merged.json");
    std::fs::write(&merged_json, serde_json::to_vec(&merge_pandoc_json(docs)?)?)?;
    let mut args = vec!["-f".to_string(), "json".into(), "-t".into(), "docx".into()];
    if let Some(reference) = &first_docx {
        let stripped = work.join("reference.docx");
        if reference_doc(reference, &stripped).is_ok() {
            args.push(format!("--reference-doc={}", s(&stripped)));
        }
    }
    args.extend(["-o".to_string(), s(dest), s(&merged_json)]);
    let out = jobs::run(job, pandoc, &args).await?;
    if !out.ok() || !dest.exists() {
        return Err(jobs::explain_failure("Writing the merged document", &out));
    }
    Ok(())
}

/// Merge Word documents (and anything LibreOffice can open) into one `.docx`, in the order given,
/// each starting on a new page. Styles and page setup come from the first document.
#[tauri::command]
pub async fn merge_documents(app: AppHandle, job_id: String, inputs: Vec<String>, output: OutputSpec) -> AppResult<FileResult> {
    let files = paths::validate_inputs(&inputs)?;
    if files.len() < 2 {
        return Err(AppError::invalid("Select at least two documents to merge."));
    }
    let pandoc = binaries::require("pandoc")?;
    let soffice = binaries::resolve("soffice");
    let ctx = JobCtx::new(app, job_id, files.len());
    let first = &files[0];
    let dest = paths::resolve_destination(first, &output, "docx")?;
    if dest.is_skipped() {
        return Ok(FileResult::skipped(&dest, first));
    }
    let outcome = merge_into(Some(&ctx.handle), &pandoc, soffice.as_deref(), &files, &dest.path, |i| ctx.emit_item(i, 0.3, &files[i])).await;
    if let Err(e) = outcome {
        let _ = std::fs::remove_file(&dest.path);
        return Err(e);
    }
    let mut result = FileResult::new(&dest.path, dest.disposition);
    result.note = Some(format!("{} documents, each starting on a new page", files.len()));
    Ok(result)
}

// ------------------------------------------------------------------ OCR → searchable PDF

/// Tesseract language list such as `eng+spa`; anything else is refused.
fn valid_languages(raw: &str) -> bool {
    !raw.is_empty() && raw.len() < 80 && raw.chars().all(|c| c.is_ascii_lowercase() || c == '_' || c == '+')
}

/// Letters and digits of embedded text on the first pages: a PDF that has text needs no OCR.
async fn embedded_text_len(pdftotext: &Path, file: &Path) -> usize {
    let args = vec!["-l".to_string(), "3".into(), s(file), "-".into()];
    match jobs::run(None, pdftotext, &args).await {
        Ok(out) if out.ok() => out.stdout.chars().filter(|c| c.is_alphanumeric()).count(),
        _ => 0,
    }
}

pub struct OcrTools {
    pub pdftoppm: PathBuf,
    pub tesseract: PathBuf,
    pub pdftotext: Option<PathBuf>,
    pub qpdf: Option<PathBuf>,
}

/// Read every page of `file` with Tesseract and lay the recognised text invisibly under the
/// original page, so the PDF looks exactly the same but text can be selected, searched and copied.
/// Without qpdf, Tesseract's own PDF (page images + text) is written instead. Returns the page count.
pub async fn ocr_into(job: Option<&JobHandle>, tools: &OcrTools, file: &Path, dest: &Path, langs: &str) -> AppResult<usize> {
    if let Some(reader) = tools.pdftotext.as_deref() {
        // A scan may carry a digital page number or stamp; a real text layer has far more.
        if embedded_text_len(reader, file).await > 30 {
            return Err(AppError::new(
                ErrorKind::Unsupported,
                format!("“{}” already has selectable text — OCR is for scans.", paths::display_name(file)),
            ));
        }
    }
    let work = Work::new("ocr")?;
    // 300 dpi is what Tesseract reads best; the page images only feed recognition.
    let render = vec!["-r".to_string(), "300".into(), "-png".into(), s(file), s(&work.join("page"))];
    let out = jobs::run(job, &tools.pdftoppm, &render).await?;
    if !out.ok() {
        return Err(jobs::explain_failure("Rendering the PDF pages", &out));
    }
    let mut pages: Vec<PathBuf> = std::fs::read_dir(&work.0)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "png"))
        .collect();
    pages.sort();
    if pages.is_empty() {
        return Err(AppError::new(ErrorKind::Process, "The PDF has no pages to read."));
    }
    let list = work.join("pages.txt");
    std::fs::write(&list, pages.iter().map(|p| s(p)).collect::<Vec<_>>().join("\n"))?;

    let mut args = vec![s(&list), s(&work.join("ocr")), "-l".into(), langs.to_string()];
    if tools.qpdf.is_some() {
        args.extend(["-c".to_string(), "textonly_pdf=1".into()]);
    }
    args.push("pdf".into());
    let out = jobs::run(job, &tools.tesseract, &args).await?;
    let recognised = work.join("ocr.pdf");
    if !out.ok() || !recognised.exists() {
        if out.tail().to_lowercase().contains("failed loading language") {
            return Err(AppError::with_details(
                ErrorKind::MissingDependency,
                format!("The OCR language data for “{langs}” is not installed."),
                "Install more languages with `brew install tesseract-lang`.",
            ));
        }
        return Err(jobs::explain_failure("Recognising the text", &out));
    }
    match tools.qpdf.as_deref() {
        Some(qpdf) => {
            let args = vec![s(file), "--underlay".into(), s(&recognised), "--".into(), s(dest)];
            let out = jobs::run(job, qpdf, &args).await?;
            // qpdf exits 3 for warnings about the source; the file is still written.
            if !(out.ok() || out.status == 3) || !dest.exists() {
                return Err(jobs::explain_failure("Adding the text layer", &out));
            }
        }
        None => {
            std::fs::copy(&recognised, dest)?;
        }
    }
    Ok(pages.len())
}

/// Make scanned PDFs searchable (see [`ocr_into`]).
#[tauri::command]
pub async fn pdf_ocr(app: AppHandle, job_id: String, inputs: Vec<String>, languages: Option<String>, output: OutputSpec) -> AppResult<BatchResult> {
    let files = paths::validate_inputs(&inputs)?;
    let tools = OcrTools {
        pdftoppm: binaries::require("pdftoppm")?,
        tesseract: binaries::require("tesseract")?,
        pdftotext: binaries::resolve("pdftotext"),
        qpdf: binaries::resolve("qpdf"),
    };
    let langs = languages.filter(|l| valid_languages(l)).unwrap_or_else(|| "eng".to_string());
    let ctx = JobCtx::new(app, job_id, files.len());
    let handle = ctx.handle.clone();
    let spec = with_suffix(&output, "-searchable");
    Ok(each_file(&ctx, &files, &spec, "pdf", |f, dest| {
        let (tools, langs, handle) = (&tools, langs.clone(), handle.clone());
        async move {
            let pages = ocr_into(Some(&handle), tools, &f, &dest, &langs).await?;
            Ok(Some(format!("{pages} page{} recognised ({langs})", if pages == 1 { "" } else { "s" })))
        }
    })
    .await)
}

// ------------------------------------------------------------------ PDF/A

/// The PostScript prefix that gives Ghostscript the PDF/A output intent (sRGB).
fn pdfa_prefix(icc: &Path) -> String {
    let path = s(icc).replace('\\', "\\\\").replace('(', "\\(").replace(')', "\\)");
    format!(
        "%!\n/ICCProfile ({path}) def\n\
[/_objdef {{icc_PDFA}} /type /stream /OBJ pdfmark\n\
[{{icc_PDFA}} << /N 3 >> /PUT pdfmark\n\
[{{icc_PDFA}} ICCProfile (r) file /PUT pdfmark\n\
[/_objdef {{OutputIntent_PDFA}} /type /dict /OBJ pdfmark\n\
[{{OutputIntent_PDFA}} << /Type /OutputIntent /S /GTS_PDFA1 /DestOutputProfile {{icc_PDFA}} /OutputConditionIdentifier (sRGB) >> /PUT pdfmark\n\
[{{Catalog}} << /OutputIntents [ {{OutputIntent_PDFA}} ] >> /PUT pdfmark\n"
    )
}

/// The sRGB profile macOS ships with, the colour space a PDF/A file declares.
const SRGB_PROFILE: &str = "/System/Library/ColorSync/Profiles/sRGB Profile.icc";

/// Write `file` as PDF/A-2b, the archival format (fonts embedded, colours declared).
pub async fn pdfa_into(job: Option<&JobHandle>, gs: &Path, file: &Path, dest: &Path) -> AppResult<()> {
    let work = Work::new("pdfa")?;
    // A copy without spaces in its path, which Ghostscript's file permission wants verbatim.
    let icc = work.join("srgb.icc");
    std::fs::copy(SRGB_PROFILE, &icc)
        .map_err(|e| AppError::with_details(ErrorKind::Unsupported, "macOS's sRGB colour profile is missing.", e.to_string()))?;
    // An absolute path: a bare "PDFA_def.ps" would find Ghostscript's own sample first.
    let prefix = work.join("toolbox-pdfa.ps");
    std::fs::write(&prefix, pdfa_prefix(&icc))?;
    let args = vec![
        "-dPDFA=2".to_string(),
        "-dBATCH".into(),
        "-dNOPAUSE".into(),
        "-dNOOUTERSAVE".into(),
        "-dQUIET".into(),
        "-sDEVICE=pdfwrite".into(),
        "-sColorConversionStrategy=RGB".into(),
        "-dPDFACompatibilityPolicy=1".into(),
        format!("--permit-file-read={}", s(&icc)),
        format!("-sOutputFile={}", s(dest)),
        s(&prefix),
        s(file),
    ];
    let out = jobs::run(job, gs, &args).await?;
    if !out.ok() || !dest.exists() {
        return Err(jobs::explain_failure("Converting to PDF/A", &out));
    }
    let said = out.tail();
    if said.contains("PDF/A processing aborted") || said.contains("Failed to open the supplied ICCProfile") {
        return Err(AppError::with_details(ErrorKind::Process, "Ghostscript could not make this PDF archival.", said));
    }
    Ok(())
}

#[tauri::command]
pub async fn pdf_to_pdfa(app: AppHandle, job_id: String, inputs: Vec<String>, output: OutputSpec) -> AppResult<BatchResult> {
    let files = paths::validate_inputs(&inputs)?;
    let gs = binaries::require("gs")?;
    let ctx = JobCtx::new(app, job_id, files.len());
    let handle = ctx.handle.clone();
    let spec = with_suffix(&output, "-PDFA");
    Ok(each_file(&ctx, &files, &spec, "pdf", |f, dest| {
        let (gs, handle) = (&gs, handle.clone());
        async move {
            pdfa_into(Some(&handle), gs, &f, &dest).await?;
            Ok(Some("PDF/A-2b".to_string()))
        }
    })
    .await)
}

// ------------------------------------------------------------------ repair

/// Repair `file`: qpdf rebuilds the cross-reference table; when that is not enough, Ghostscript
/// reads what it can and writes a fresh file. Returns what was done.
pub async fn repair_into(job: Option<&JobHandle>, qpdf: Option<&Path>, gs: Option<&Path>, file: &Path, dest: &Path) -> AppResult<&'static str> {
    if let Some(qpdf) = qpdf {
        let out = jobs::run(job, qpdf, &[s(file), s(dest)]).await?;
        if out.ok() && dest.exists() {
            return Ok("Rebuilt the file structure (qpdf)");
        }
        if out.status == 3 && dest.exists() && gs.is_none() {
            return Ok("Recovered what qpdf could; some damage may remain");
        }
    }
    let gs = gs.ok_or_else(|| AppError::new(ErrorKind::MissingDependency, "This PDF needs Ghostscript to be repaired: brew install ghostscript"))?;
    let args = vec![
        "-dBATCH".to_string(),
        "-dNOPAUSE".into(),
        "-dQUIET".into(),
        "-dSAFER".into(),
        "-sDEVICE=pdfwrite".into(),
        format!("-sOutputFile={}", s(dest)),
        s(file),
    ];
    let out = jobs::run(job, gs, &args).await?;
    if !out.ok() || !dest.exists() {
        return Err(jobs::explain_failure("Repairing the PDF", &out));
    }
    Ok("Rewritten from what could be read (Ghostscript)")
}

#[tauri::command]
pub async fn repair_pdf(app: AppHandle, job_id: String, inputs: Vec<String>, output: OutputSpec) -> AppResult<BatchResult> {
    let files = paths::validate_inputs(&inputs)?;
    let qpdf = binaries::resolve("qpdf");
    let gs = binaries::resolve("gs");
    if qpdf.is_none() && gs.is_none() {
        binaries::require("qpdf")?;
    }
    let ctx = JobCtx::new(app, job_id, files.len());
    let handle = ctx.handle.clone();
    let spec = with_suffix(&output, "-repaired");
    Ok(each_file(&ctx, &files, &spec, "pdf", |f, dest| {
        let (qpdf, gs, handle) = (qpdf.as_deref(), gs.as_deref(), handle.clone());
        async move { Ok(Some(repair_into(Some(&handle), qpdf, gs, &f, &dest).await?.to_string())) }
    })
    .await)
}

// ------------------------------------------------------------------ remove background

/// Cut the main subject out with Vision (macOS 14+) and write it as a PNG with transparency.
/// The paths travel as arguments; nothing is spliced into the script.
const REMOVE_BACKGROUND_JS: &str = r#"
ObjC.import('Foundation'); ObjC.import('AppKit'); ObjC.import('Vision'); ObjC.import('CoreImage');
function run(argv) {
  if (typeof $.VNGenerateForegroundInstanceMaskRequest === 'undefined') return 'ERR:OLD';
  const handler = $.VNImageRequestHandler.alloc.initWithURLOptions($.NSURL.fileURLWithPath(argv[0]), $({}));
  const request = $.VNGenerateForegroundInstanceMaskRequest.alloc.init;
  const err = Ref();
  if (!handler.performRequestsError($([request]), err)) return 'ERR:' + (err[0] ? err[0].localizedDescription.js : 'Vision failed');
  const results = request.results;
  if (!results || results.count === 0) return 'ERR:NOSUBJECT';
  const observation = results.objectAtIndex(0);
  const maskErr = Ref();
  const buffer = observation.generateMaskedImageOfInstancesFromRequestHandlerCroppedToInstancesExtentError(observation.allInstances, handler, false, maskErr);
  if (!buffer) return 'ERR:' + (maskErr[0] ? maskErr[0].localizedDescription.js : 'no mask');
  const image = $.CIImage.imageWithCVPixelBuffer(buffer);
  const space = $.CGColorSpaceCreateWithName($.kCGColorSpaceSRGB);
  const writeErr = Ref();
  const ok = $.CIContext.context.writePNGRepresentationOfImageToURLFormatColorSpaceOptionsError(image, $.NSURL.fileURLWithPath(argv[1]), $.kCIFormatRGBA8, space, $({}), writeErr);
  return ok ? 'OK' : 'ERR:' + (writeErr[0] ? writeErr[0].localizedDescription.js : 'could not write the PNG');
}
"#;

const OSASCRIPT: &str = "/usr/bin/osascript";

/// Cut the subject of `file` out into the PNG `dest`.
pub async fn cutout_into(job: Option<&JobHandle>, file: &Path, dest: &Path) -> AppResult<()> {
    let args = vec!["-l".to_string(), "JavaScript".into(), "-e".into(), REMOVE_BACKGROUND_JS.into(), s(file), s(dest)];
    let out = jobs::run(job, Path::new(OSASCRIPT), &args).await?;
    match out.stdout.trim() {
        "OK" if dest.exists() => Ok(()),
        "ERR:NOSUBJECT" => Err(AppError::new(ErrorKind::Unsupported, format!("No clear subject was found in “{}”.", paths::display_name(file)))),
        "ERR:OLD" => Err(AppError::unsupported("Removing backgrounds needs macOS 14 Sonoma or later.")),
        other => Err(AppError::with_details(ErrorKind::Process, "The background could not be removed.", format!("{other}\n{}", out.tail()))),
    }
}

#[tauri::command]
pub async fn remove_background(app: AppHandle, job_id: String, inputs: Vec<String>, output: OutputSpec) -> AppResult<BatchResult> {
    let files = paths::validate_inputs(&inputs)?;
    let ctx = JobCtx::new(app, job_id, files.len());
    let handle = ctx.handle.clone();
    let spec = with_suffix(&output, "-cutout");
    Ok(each_file(&ctx, &files, &spec, "png", |f, dest| {
        let handle = handle.clone();
        async move {
            cutout_into(Some(&handle), &f, &dest).await?;
            Ok(None)
        }
    })
    .await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merged_documents_start_on_new_pages_and_keep_the_first_metadata() {
        let a = serde_json::json!({ "pandoc-api-version": [1, 23], "meta": { "title": "A" }, "blocks": [{ "t": "Para", "c": [] }] });
        let b = serde_json::json!({ "pandoc-api-version": [1, 23], "meta": { "title": "B" }, "blocks": [{ "t": "Para", "c": [] }, { "t": "Para", "c": [] }] });
        let merged = merge_pandoc_json(vec![a, b]).unwrap();
        let blocks = merged["blocks"].as_array().unwrap();
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[1]["t"], "RawBlock");
        assert_eq!(merged["meta"]["title"], "A");
        assert!(merge_pandoc_json(vec![]).is_err());
    }

    #[test]
    fn only_plain_tesseract_language_lists_pass() {
        assert!(valid_languages("eng"));
        assert!(valid_languages("eng+spa"));
        assert!(valid_languages("chi_sim"));
        assert!(!valid_languages(""));
        assert!(!valid_languages("eng;rm -rf"));
        assert!(!valid_languages("ENG"));
    }

    #[test]
    fn the_pdfa_prefix_escapes_the_profile_path() {
        let text = pdfa_prefix(Path::new("/tmp/a (1)/srgb.icc"));
        assert!(text.contains("(/tmp/a \\(1\\)/srgb.icc)"));
        assert!(text.contains("/GTS_PDFA1"));
    }

    /// The real programs on real files. Each test is skipped where its programs are missing.
    mod real_tools {
        use super::*;

        fn scratch(tag: &str) -> Work {
            Work::new(&format!("test-{tag}")).unwrap()
        }

        fn run<T>(f: impl std::future::Future<Output = T>) -> T {
            tauri::async_runtime::block_on(f)
        }

        /// A Word file with a heading, some text and (optionally) a picture, written by Pandoc.
        fn docx(pandoc: &Path, dir: &Work, name: &str, body: &str) -> PathBuf {
            let md = dir.join(format!("{name}.md"));
            std::fs::write(&md, body).unwrap();
            let out = dir.join(format!("{name}.docx"));
            let status = std::process::Command::new(pandoc).arg(&md).arg("-o").arg(&out).current_dir(&dir.0).status().unwrap();
            assert!(status.success());
            out
        }

        fn png(dir: &Work) -> PathBuf {
            // A 64×64 red square is enough for a picture to be carried along.
            let path = dir.join("pic.png");
            image::RgbaImage::from_pixel(64, 64, image::Rgba([200, 30, 30, 255])).save(&path).unwrap();
            path
        }

        fn docx_xml(path: &Path) -> (String, usize) {
            use std::io::Read;
            let mut zip = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
            let media = (0..zip.len()).filter(|&i| zip.by_index(i).unwrap().name().unwrap().starts_with("word/media/")).count();
            let mut text = String::new();
            zip.by_name("word/document.xml").unwrap().read_to_string(&mut text).unwrap();
            (text, media)
        }

        #[test]
        fn word_documents_merge_in_order_with_page_breaks_and_one_copy_of_each_picture() {
            let Some(pandoc) = binaries::resolve("pandoc") else { return };
            let dir = scratch("merge");
            png(&dir);
            let a = docx(&pandoc, &dir, "a", "# First\n\nAlpha text.\n\n![pic](pic.png)\n");
            let b = docx(&pandoc, &dir, "b", "# Second\n\nBeta text.\n");
            let c = docx(&pandoc, &dir, "c", "# Third\n\nGamma text.\n");
            let dest = dir.join("merged.docx");
            run(merge_into(None, &pandoc, None, &[a, b, c], &dest, |_| {})).unwrap();
            let (xml, media) = docx_xml(&dest);
            let (alpha, beta, gamma) = (xml.find("Alpha").unwrap(), xml.find("Beta").unwrap(), xml.find("Gamma").unwrap());
            assert!(alpha < beta && beta < gamma, "documents keep their order");
            assert_eq!(xml.matches("w:type=\"page\"").count(), 2, "a page break between each document");
            assert_eq!(media, 1, "the first document's picture is stored once");
        }

        #[test]
        fn an_odt_is_merged_through_libreoffice() {
            let (Some(pandoc), Some(soffice)) = (binaries::resolve("pandoc"), binaries::resolve("soffice")) else { return };
            let dir = scratch("merge-odt");
            let a = docx(&pandoc, &dir, "a", "# Word part\n\nFrom Word.\n");
            let odt_src = docx(&pandoc, &dir, "b", "# ODT part\n\nFrom LibreOffice.\n");
            let odt_dir = dir.join("odt");
            std::fs::create_dir_all(&odt_dir).unwrap();
            let odt = run(super::super::super::pdf::office_convert(None, &soffice, &odt_src, "odt", &odt_dir)).unwrap();
            let dest = dir.join("merged.docx");
            run(merge_into(None, &pandoc, Some(&soffice), &[a, odt], &dest, |_| {})).unwrap();
            let (xml, _) = docx_xml(&dest);
            assert!(xml.contains("From Word") && xml.contains("From LibreOffice"));
        }

        /// A PDF whose page is only a picture of text — a scan.
        fn scanned_pdf(dir: &Work) -> Option<PathBuf> {
            let soffice = binaries::resolve("soffice")?;
            let pdftoppm = binaries::resolve("pdftoppm")?;
            let magick = binaries::resolve("magick")?;
            let txt = dir.join("letter.txt");
            std::fs::write(&txt, "Quarterly report\n\nRevenue grew by twelve percent this quarter.\n").unwrap();
            let pdf = run(super::super::super::pdf::office_convert(None, &soffice, &txt, "pdf", &dir.0)).ok()?;
            let status = std::process::Command::new(pdftoppm).args(["-r", "150", "-png", "-singlefile"]).arg(&pdf).arg(dir.join("scan")).status().ok()?;
            assert!(status.success());
            let scan = dir.join("scan.pdf");
            let status = std::process::Command::new(magick).arg(dir.join("scan.png")).arg(&scan).status().ok()?;
            assert!(status.success());
            Some(scan)
        }

        fn pdf_text(pdf: &Path) -> String {
            let out = std::process::Command::new(binaries::resolve("pdftotext").unwrap()).arg(pdf).arg("-").output().unwrap();
            String::from_utf8_lossy(&out.stdout).to_string()
        }

        #[test]
        fn a_scan_becomes_searchable_without_growing() {
            let (Some(pdftoppm), Some(tesseract)) = (binaries::resolve("pdftoppm"), binaries::resolve("tesseract")) else { return };
            let dir = scratch("ocr");
            let Some(scan) = scanned_pdf(&dir) else { return };
            assert!(!pdf_text(&scan).contains("Quarterly"), "the scan starts without text");
            let tools = OcrTools { pdftoppm, tesseract, pdftotext: binaries::resolve("pdftotext"), qpdf: binaries::resolve("qpdf") };
            let dest = dir.join("searchable.pdf");
            assert_eq!(run(ocr_into(None, &tools, &scan, &dest, "eng")).unwrap(), 1);
            assert!(pdf_text(&dest).contains("Quarterly"), "the text can now be found");
            if tools.qpdf.is_some() {
                let (before, after) = (std::fs::metadata(&scan).unwrap().len(), std::fs::metadata(&dest).unwrap().len());
                assert!(after < before * 2, "the original page is kept, not re-rendered ({before} → {after})");
            }
            // A PDF that already has text is refused rather than doubled.
            assert!(run(ocr_into(None, &tools, &dest, &dir.join("again.pdf"), "eng")).is_err());
        }

        #[test]
        fn pdfa_declares_its_output_intent() {
            let (Some(gs), Some(soffice)) = (binaries::resolve("gs"), binaries::resolve("soffice")) else { return };
            let dir = scratch("pdfa");
            let txt = dir.join("note.txt");
            std::fs::write(&txt, "Archive me\n").unwrap();
            let pdf = run(super::super::super::pdf::office_convert(None, &soffice, &txt, "pdf", &dir.0)).unwrap();
            let dest = dir.join("archived.pdf");
            run(pdfa_into(None, &gs, &pdf, &dest)).unwrap();
            let bytes = std::fs::read(&dest).unwrap();
            let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
            assert!(has(b"pdfaid:part"), "PDF/A identification in the metadata");
            assert!(has(b"OutputIntent"), "an output intent");
        }

        #[test]
        fn a_pdf_with_a_broken_cross_reference_table_is_repaired() {
            let Some(soffice) = binaries::resolve("soffice") else { return };
            let (qpdf, gs) = (binaries::resolve("qpdf"), binaries::resolve("gs"));
            if qpdf.is_none() && gs.is_none() {
                return;
            }
            let dir = scratch("repair");
            let txt = dir.join("note.txt");
            std::fs::write(&txt, "Damaged but readable\n").unwrap();
            let pdf = run(super::super::super::pdf::office_convert(None, &soffice, &txt, "pdf", &dir.0)).unwrap();
            let mut bytes = std::fs::read(&pdf).unwrap();
            let at = bytes.windows(9).rposition(|w| w == b"startxref").unwrap();
            bytes.splice(at + 10..at + 16, b"999999".iter().copied());
            let broken = dir.join("broken.pdf");
            std::fs::write(&broken, &bytes).unwrap();
            let dest = dir.join("fixed.pdf");
            run(repair_into(None, qpdf.as_deref(), gs.as_deref(), &broken, &dest)).unwrap();
            if binaries::resolve("pdftotext").is_some() {
                assert!(pdf_text(&dest).contains("Damaged but readable"));
            }
        }

        #[test]
        fn the_subject_of_a_photo_is_cut_out() {
            let photo = Path::new("/Library/User Pictures/Animals/Eagle.heic");
            if !photo.exists() {
                return;
            }
            let dir = scratch("cutout");
            let dest = dir.join("eagle.png");
            run(cutout_into(None, photo, &dest)).unwrap();
            let img = image::open(&dest).unwrap().to_rgba8();
            let transparent = img.pixels().filter(|p| p[3] == 0).count();
            assert!(transparent > (img.width() * img.height()) as usize / 10, "a good part of the background is gone");
            assert!(img.pixels().any(|p| p[3] == 255), "the subject stays");
        }
    }
}
