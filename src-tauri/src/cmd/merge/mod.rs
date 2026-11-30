//! Merging and splitting everything the "merge online" sites merge: PowerPoint decks, Excel
//! workbooks and CSV tables, audio, video, images and text files. Each command keeps the order
//! the files were selected in.
//!
//! - PowerPoint: slide by slide with their own design ([`pptx`]); split into one deck per slide.
//! - Spreadsheets: every sheet into one workbook, or every table stacked into one ([`sheets`]);
//!   split into one file per sheet.
//! - Audio and video: joined without re-encoding when they match, otherwise re-encoded to one
//!   format, size and frame rate (letterboxed, never stretched).
//! - Images: one tall or one wide picture.
//! - Text, Markdown, code, JSON, YAML: one file.

pub mod pptx;
pub mod sheets;

use super::docs::Work;
use super::{media, pdf};
use crate::binaries;
use crate::error::{AppError, AppResult, ErrorKind};
use crate::jobs::{JobCtx, JobHandle};
use crate::paths::{self, Disposition, OutputSpec};
use crate::types::{now_ms, BatchResult, FileResult};
use std::path::{Path, PathBuf};
use tauri::AppHandle;

/// Office Open XML decks, merged directly.
const DECKS: &[&str] = &["pptx", "pptm", "ppsx", "ppsm", "potx", "potm"];
/// Workbooks `calamine` reads directly.
const BOOKS: &[&str] = &["xlsx", "xlsm", "xlsb", "xls", "xla", "xlam", "ods"];
const TABLES: &[&str] = &["csv", "tsv", "tab"];

fn needs_office(file: &Path) -> AppError {
    AppError::new(
        ErrorKind::MissingDependency,
        format!("“{}” needs LibreOffice to be opened: brew install --cask libreoffice", paths::display_name(file)),
    )
}

fn joined(notes: &[String]) -> String {
    notes.join("; ")
}

/// Run blocking work (zip and XML crunching) off the async runtime.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> AppResult<T> + Send + 'static) -> AppResult<T> {
    tokio::task::spawn_blocking(f).await.map_err(|e| AppError::internal(e.to_string()))?
}

/// `dir/<stem> <what>`, the folder a split writes into.
fn split_folder(file: &Path, output: &OutputSpec, what: &str) -> AppResult<PathBuf> {
    let dir = paths::output_dir_for(file, output)?.join(format!("{} {what}", paths::stem(file)));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Move a finished file from scratch space to where it belongs (they may be different disks).
fn deliver(from: &Path, to: &Path) -> AppResult<()> {
    if std::fs::rename(from, to).is_err() {
        std::fs::copy(from, to)?;
        let _ = std::fs::remove_file(from);
    }
    Ok(())
}

// ------------------------------------------------------------------ PowerPoint

/// Every deck as an Office Open XML file: `.ppt`, Keynote and OpenDocument decks are turned
/// into `.pptx` by LibreOffice first.
async fn as_decks(ctx: &JobCtx, files: &[PathBuf], work: &Work) -> AppResult<Vec<PathBuf>> {
    let soffice = binaries::resolve("soffice");
    let mut out = Vec::new();
    for (i, f) in files.iter().enumerate() {
        ctx.bail_if_cancelled()?;
        ctx.emit_item(i, 0.2, f);
        if DECKS.contains(&paths::extension(f).as_str()) {
            out.push(f.clone());
            continue;
        }
        let office = soffice.as_deref().ok_or_else(|| needs_office(f))?;
        let dir = work.join(format!("deck-{i}"));
        std::fs::create_dir_all(&dir)?;
        out.push(pdf::office_convert(Some(&ctx.handle), office, f, "pptx", &dir).await?);
    }
    Ok(out)
}

/// Merge presentations into one `.pptx`, slides in the order the files were given, each slide
/// keeping its own design, notes and media.
#[tauri::command]
pub async fn merge_presentations(app: AppHandle, job_id: String, inputs: Vec<String>, output: OutputSpec) -> AppResult<FileResult> {
    let files = paths::validate_inputs(&inputs)?;
    if files.len() < 2 {
        return Err(AppError::invalid("Select at least two presentations to merge."));
    }
    let ctx = JobCtx::new(app, job_id, files.len() + 1);
    let first = &files[0];
    let dest = paths::resolve_destination(first, &output, "pptx")?;
    if dest.is_skipped() {
        return Ok(FileResult::skipped(&dest, first));
    }
    let work = Work::new("slides")?;
    let decks = as_decks(&ctx, &files, &work).await?;
    ctx.emit_item(files.len(), 0.5, first);
    let rest: Vec<pptx::Source> = decks.iter().zip(&files).skip(1).map(|(p, f)| pptx::Source { path: p.clone(), label: paths::stem(f) }).collect();
    let (head, target) = (decks[0].clone(), dest.path.clone());
    let report = blocking(move || pptx::merge(&head, &rest, &target)).await;
    let report = match report {
        Ok(r) => r,
        Err(e) => {
            let _ = std::fs::remove_file(&dest.path);
            return Err(e);
        }
    };
    let mut notes = vec![format!("{} slides from {} presentations", report.slides, files.len())];
    notes.extend(report.notes);
    Ok(FileResult::new(&dest.path, dest.disposition).with_note(joined(&notes)))
}

/// Every slide of each presentation as a presentation of its own, in a folder beside it.
#[tauri::command]
pub async fn split_presentation(app: AppHandle, job_id: String, inputs: Vec<String>, output: OutputSpec) -> AppResult<BatchResult> {
    let files = paths::validate_inputs(&inputs)?;
    let ctx = JobCtx::new(app, job_id, files.len());
    let started = now_ms();
    let mut batch = BatchResult::default();
    let work = Work::new("split-slides")?;
    for (i, f) in files.iter().enumerate() {
        if ctx.is_cancelled() {
            batch.cancelled = true;
            break;
        }
        ctx.emit_item(i, 0.1, f);
        let outcome: AppResult<Vec<PathBuf>> = async {
            let deck = as_decks(&ctx, std::slice::from_ref(f), &work).await?.remove(0);
            let folder = split_folder(f, &output, "slides")?;
            let stem = paths::stem(f);
            blocking(move || pptx::split(&deck, &folder, &stem)).await
        }
        .await;
        match outcome {
            Ok(made) => batch.results.extend(made.iter().map(|p| FileResult::from_source(p, f, Disposition::Created))),
            Err(e) => batch.push_failure(f, e),
        }
    }
    batch.elapsed_ms = now_ms().saturating_sub(started);
    Ok(batch)
}

// ------------------------------------------------------------------ spreadsheets

/// Each file as LibreOffice flat XML, converted in one LibreOffice run. CSV files are read here
/// (separator and encoding guessed properly) and handed over as a plain workbook.
async fn as_flat_books(job: Option<&JobHandle>, soffice: &Path, files: &[PathBuf], work: &Work) -> AppResult<Vec<String>> {
    let mut sources = Vec::new();
    for (i, f) in files.iter().enumerate() {
        // Each gets its own name, so two files called "data" do not overwrite each other.
        let ext = paths::extension(f);
        let source = if TABLES.contains(&ext.as_str()) {
            let csv = sheets::read_csv(f)?;
            let path = work.join(format!("book{i}.xlsx"));
            sheets::write_xlsx(&path, &paths::stem(f), &sheets::csv_table(&csv.rows, csv.delimiter), false)?;
            path
        } else {
            let path = work.join(format!("book{i}.{ext}"));
            std::fs::copy(f, &path)?;
            path
        };
        sources.push(source);
    }
    if let Some(job) = job {
        job.bail_if_cancelled()?;
    }
    let flat_dir = work.join("flat");
    std::fs::create_dir_all(&flat_dir)?;
    let flat = pdf::office_convert_all(job, soffice, &sources, "fods", &flat_dir).await?;
    flat.iter().map(|p| Ok(std::fs::read_to_string(p)?)).collect()
}

/// The format a merged or split workbook is written in: ODS stays ODS, everything else is Excel.
fn workbook_ext(first: &Path) -> &'static str {
    match paths::extension(first).as_str() {
        "ods" | "fods" | "ots" => "ods",
        _ => "xlsx",
    }
}

/// One table per file, as values: the first sheet of a workbook, or the CSV itself.
async fn read_tables(ctx: &JobCtx, files: &[PathBuf], work: &Work) -> AppResult<Vec<sheets::Table>> {
    let soffice = binaries::resolve("soffice");
    let mut tables = Vec::new();
    for (i, f) in files.iter().enumerate() {
        ctx.bail_if_cancelled()?;
        ctx.emit_item(i, 0.3, f);
        let ext = paths::extension(f);
        let table = if TABLES.contains(&ext.as_str()) {
            let csv = sheets::read_csv(f)?;
            sheets::csv_table(&csv.rows, csv.delimiter)
        } else if BOOKS.contains(&ext.as_str()) {
            let f = f.clone();
            blocking(move || sheets::read_first_sheet(&f)).await?
        } else {
            // Numbers and the like: LibreOffice reads them, calamine reads the result.
            let office = soffice.as_deref().ok_or_else(|| needs_office(f))?;
            let dir = work.join(format!("table-{i}"));
            std::fs::create_dir_all(&dir)?;
            let xlsx = pdf::office_convert(Some(&ctx.handle), office, f, "xlsx", &dir).await?;
            blocking(move || sheets::read_first_sheet(&xlsx)).await?
        };
        tables.push(table);
    }
    Ok(tables)
}

/// Merge spreadsheets. `mode` "sheets" puts every sheet of every file into one workbook;
/// "rows" stacks the tables into one (CSV stays CSV, anything else becomes Excel).
#[tauri::command]
pub async fn merge_spreadsheets(app: AppHandle, job_id: String, inputs: Vec<String>, mode: String, output: OutputSpec) -> AppResult<FileResult> {
    let files = paths::validate_inputs(&inputs)?;
    if files.len() < 2 {
        return Err(AppError::invalid("Select at least two files to merge."));
    }
    let ctx = JobCtx::new(app, job_id, files.len() + 1);
    let first = &files[0];
    let work = Work::new("sheets")?;

    if mode == "rows" {
        let all_csv = files.iter().all(|f| TABLES.contains(&paths::extension(f).as_str()));
        let ext = if all_csv { paths::extension(first) } else { "xlsx".to_string() };
        let dest = paths::resolve_destination(first, &output, &ext)?;
        if dest.is_skipped() {
            return Ok(FileResult::skipped(&dest, first));
        }
        let tables = read_tables(&ctx, &files, &work).await?;
        let how = sheets::stacking(&tables);
        let table = if all_csv {
            // CSV in, CSV out: every value exactly as it was written.
            let raw: Vec<sheets::Table> = files.iter().map(|f| Ok(sheets::text_table(&sheets::read_csv(f)?.rows))).collect::<AppResult<_>>()?;
            sheets::stack_as(&raw, &how)
        } else {
            sheets::stack_as(&tables, &how)
        };
        let rows = table.len().saturating_sub(usize::from(how != sheets::Stacking::Plain));
        if all_csv {
            let csv = sheets::read_csv(first)?;
            std::fs::write(&dest.path, sheets::write_csv(&sheets::table_to_strings(&table), csv.delimiter, csv.bom))?;
        } else {
            sheets::write_xlsx(&dest.path, "Combined", &table, how != sheets::Stacking::Plain)?;
        }
        let mut note = format!("{rows} rows from {} files", files.len());
        if how == sheets::Stacking::ByName {
            note.push_str("; columns lined up by name");
        }
        return Ok(FileResult::new(&dest.path, dest.disposition).with_note(note));
    }

    let soffice = binaries::resolve("soffice").ok_or_else(|| needs_office(first))?;
    let ext = workbook_ext(first);
    let dest = paths::resolve_destination(first, &output, ext)?;
    if dest.is_skipped() {
        return Ok(FileResult::skipped(&dest, first));
    }
    ctx.emit_item(0, 0.3, first);
    let flat = as_flat_books(Some(&ctx.handle), &soffice, &files, &work).await?;
    ctx.emit_item(files.len(), 0.2, first);
    let books: Vec<sheets::Book> = flat.into_iter().zip(&files).map(|(xml, f)| sheets::Book { xml, label: paths::stem(f) }).collect();
    let (xml, report) = blocking(move || sheets::merge_books(&books)).await?;
    let merged = work.join("merged.fods");
    std::fs::write(&merged, xml)?;
    let out_dir = work.join("out");
    std::fs::create_dir_all(&out_dir)?;
    let made = pdf::office_convert(Some(&ctx.handle), &soffice, &merged, ext, &out_dir).await?;
    deliver(&made, &dest.path)?;
    let mut note = format!("{} sheets from {} files", report.sheets, files.len());
    if report.skipped_pivots {
        note.push_str("; pivot tables were left out");
    }
    Ok(FileResult::new(&dest.path, dest.disposition).with_note(note))
}

/// Every sheet of each workbook as a file of its own, in a folder beside it.
#[tauri::command]
pub async fn split_spreadsheet(app: AppHandle, job_id: String, inputs: Vec<String>, output: OutputSpec) -> AppResult<BatchResult> {
    let files = paths::validate_inputs(&inputs)?;
    let soffice = binaries::require("soffice")?;
    let ctx = JobCtx::new(app, job_id, files.len());
    let started = now_ms();
    let mut batch = BatchResult::default();
    for (i, f) in files.iter().enumerate() {
        if ctx.is_cancelled() {
            batch.cancelled = true;
            break;
        }
        ctx.emit_item(i, 0.1, f);
        let outcome: AppResult<Vec<PathBuf>> = async {
            let work = Work::new("split-sheets")?;
            let xml = as_flat_books(Some(&ctx.handle), &soffice, std::slice::from_ref(f), &work).await?.remove(0);
            let names = sheets::sheet_names(&xml);
            if names.len() < 2 {
                return Err(AppError::new(ErrorKind::InvalidInput, format!("“{}” has a single sheet — there is nothing to split.", paths::display_name(f))));
            }
            let parts_dir = work.join("parts");
            std::fs::create_dir_all(&parts_dir)?;
            let stem = paths::stem(f);
            let mut parts = Vec::new();
            for (k, name) in names.iter().enumerate() {
                let one = sheets::only_sheet(&xml, k).ok_or_else(|| AppError::internal("A sheet went missing."))?;
                let part = parts_dir.join(format!("{}.fods", paths::sanitize_filename(&format!("{stem} - {name}"))));
                let part = paths::unique_path(&part);
                std::fs::write(&part, one)?;
                parts.push(part);
            }
            let ext = workbook_ext(f);
            let out_dir = work.join("out");
            std::fs::create_dir_all(&out_dir)?;
            let made = pdf::office_convert_all(Some(&ctx.handle), &soffice, &parts, ext, &out_dir).await?;
            let folder = split_folder(f, &output, "sheets")?;
            let mut delivered = Vec::new();
            for m in made {
                let target = paths::unique_path(&folder.join(paths::display_name(&m)));
                deliver(&m, &target)?;
                delivered.push(target);
            }
            Ok(delivered)
        }
        .await;
        match outcome {
            Ok(made) => batch.results.extend(made.iter().map(|p| FileResult::from_source(p, f, Disposition::Created))),
            Err(e) => batch.push_failure(f, e),
        }
    }
    batch.elapsed_ms = now_ms().saturating_sub(started);
    Ok(batch)
}

// ------------------------------------------------------------------ audio and video

/// The encoder arguments for an audio file of type `ext`; anything else becomes `.m4a`.
fn audio_codec(ext: &str) -> (&'static str, Vec<&'static str>) {
    match ext {
        "mp3" => ("mp3", vec!["-c:a", "libmp3lame", "-q:a", "2"]),
        "wav" => ("wav", vec!["-c:a", "pcm_s16le"]),
        "aiff" | "aif" => ("aiff", vec!["-c:a", "pcm_s16be"]),
        "flac" => ("flac", vec!["-c:a", "flac"]),
        "ogg" | "oga" => ("ogg", vec!["-c:a", "libvorbis", "-q:a", "5"]),
        "opus" => ("opus", vec!["-c:a", "libopus", "-b:a", "128k"]),
        "m4b" => ("m4b", vec!["-c:a", "aac", "-b:a", "192k"]),
        _ => ("m4a", vec!["-c:a", "aac", "-b:a", "192k"]),
    }
}

fn is_audio_file(f: &Path) -> bool {
    super::files::kind_for_extension(&paths::extension(f)) == "audio" || matches!(paths::extension(f).as_str(), "m4b" | "mka")
}

/// Whether the files can be joined by copying their streams: same container, codecs and shape.
fn copyable(infos: &[media::MediaInfo], exts: &[String], video: bool) -> bool {
    let first = &infos[0];
    let same = |a: &Option<media::StreamInfo>, b: &Option<media::StreamInfo>, picture: bool| match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            a.codec == b.codec
                && if picture {
                    a.width == b.width && a.height == b.height && a.fps.map(|f| (f * 100.0).round()) == b.fps.map(|f| (f * 100.0).round())
                } else {
                    a.sample_rate == b.sample_rate && a.channels == b.channels
                }
        }
        _ => false,
    };
    exts.iter().all(|e| *e == exts[0])
        && infos.iter().all(|i| same(&first.audio, &i.audio, false) && (!video || same(&first.video, &i.video, true)))
}

/// How to join `files`: the output extension, FFmpeg's arguments (without the output path)
/// and a note on what was done.
fn join_plan(files: &[PathBuf], infos: &[media::MediaInfo], work: &Work) -> AppResult<(String, Vec<String>, &'static str)> {
    let video = !files.iter().all(|f| is_audio_file(f));
    if video {
        if let Some((f, _)) = files.iter().zip(infos).find(|(_, i)| i.video.is_none()) {
            return Err(AppError::invalid(format!("“{}” has no picture — join it with other audio instead.", paths::display_name(f))));
        }
    }
    let exts: Vec<String> = files.iter().map(|f| paths::extension(f)).collect();
    Ok(if copyable(infos, &exts, video) {
        // Same everything: the streams are copied one after the other, no quality lost.
        let list = work.join("list.txt");
        let body: String = files.iter().map(|f| format!("file '{}'\n", f.to_string_lossy().replace('\'', "'\\''"))).collect();
        std::fs::write(&list, body)?;
        let mut args: Vec<String> = ["-f", "concat", "-safe", "0", "-i"].iter().map(|s| s.to_string()).collect();
        args.push(list.to_string_lossy().to_string());
        if video {
            args.extend(["-map", "0:v:0", "-map", "0:a?", "-c", "copy"].iter().map(|s| s.to_string()));
        } else {
            args.extend(["-map", "0:a", "-c", "copy"].iter().map(|s| s.to_string()));
        }
        (exts[0].clone(), args, "joined without re-encoding")
    } else if video {
        let (w, h, fps) = {
            let v = infos[0].video.as_ref().unwrap();
            let even = |n: u32| (n.max(2) / 2) * 2;
            (even(v.width.unwrap_or(1280)), even(v.height.unwrap_or(720)), v.fps.filter(|f| *f > 1.0).unwrap_or(30.0).min(60.0))
        };
        let ext = if matches!(exts[0].as_str(), "mp4" | "mov" | "m4v" | "mkv") { exts[0].clone() } else { "mp4".to_string() };
        let with_sound = infos.iter().any(|i| i.audio.is_some());
        let mut args: Vec<String> = Vec::new();
        for f in files {
            args.extend(["-i".to_string(), f.to_string_lossy().to_string()]);
        }
        let mut graph = String::new();
        let mut silent = files.len();
        let mut chain = String::new();
        for (i, info) in infos.iter().enumerate() {
            graph.push_str(&format!(
                "[{i}:v:0]scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1,fps={fps:.3},format=yuv420p[v{i}];"
            ));
            chain.push_str(&format!("[v{i}]"));
            if with_sound {
                let source = if info.audio.is_some() {
                    format!("{i}:a:0")
                } else {
                    // A clip without sound gets silence of its own length.
                    args.extend([
                        "-f".to_string(),
                        "lavfi".into(),
                        "-t".into(),
                        format!("{:.3}", info.duration.unwrap_or(1.0)),
                        "-i".into(),
                        "anullsrc=r=48000:cl=stereo".into(),
                    ]);
                    silent += 1;
                    format!("{}:a:0", silent - 1)
                };
                graph.push_str(&format!("[{source}]aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo[a{i}];"));
                chain.push_str(&format!("[a{i}]"));
            }
        }
        let n = files.len();
        graph.push_str(&format!("{chain}concat=n={n}:v=1:a={}[v]{}", u8::from(with_sound), if with_sound { "[a]" } else { "" }));
        args.extend(["-filter_complex".to_string(), graph, "-map".into(), "[v]".into()]);
        if with_sound {
            args.extend(["-map".to_string(), "[a]".into(), "-c:a".into(), "aac".into(), "-b:a".into(), "192k".into()]);
        }
        args.extend(["-c:v", "libx264", "-preset", "medium", "-crf", "20", "-movflags", "+faststart"].iter().map(|s| s.to_string()));
        (ext, args, "re-encoded to one size and frame rate")
    } else {
        let rate = infos.iter().filter_map(|i| i.audio.as_ref()?.sample_rate).max().unwrap_or(44_100).clamp(8_000, 48_000);
        let layout = if infos.iter().any(|i| i.audio.as_ref().and_then(|a| a.channels).unwrap_or(2) >= 2) { "stereo" } else { "mono" };
        let (ext, codec) = audio_codec(&exts[0]);
        let mut args: Vec<String> = Vec::new();
        for f in files {
            args.extend(["-i".to_string(), f.to_string_lossy().to_string()]);
        }
        let mut graph = String::new();
        let mut chain = String::new();
        for i in 0..files.len() {
            graph.push_str(&format!("[{i}:a:0]aresample={rate},aformat=sample_fmts=fltp:channel_layouts={layout}[a{i}];"));
            chain.push_str(&format!("[a{i}]"));
        }
        graph.push_str(&format!("{chain}concat=n={}:v=0:a=1[a]", files.len()));
        args.extend(["-filter_complex".to_string(), graph, "-map".into(), "[a]".into()]);
        args.extend(codec.iter().map(|s| s.to_string()));
        (ext.to_string(), args, "re-encoded to one format")
    })
}

/// Join audio or video files into one, in order.
#[tauri::command]
pub async fn join_media(app: AppHandle, job_id: String, inputs: Vec<String>, output: OutputSpec) -> AppResult<FileResult> {
    let files = paths::validate_inputs(&inputs)?;
    if files.len() < 2 {
        return Err(AppError::invalid("Select at least two files to join."));
    }
    binaries::require("ffmpeg")?;
    let ctx = JobCtx::new(app, job_id, 1);
    let first = &files[0];
    let mut infos = Vec::new();
    for f in &files {
        infos.push(media::probe(f).await?);
    }
    let total: f64 = infos.iter().filter_map(|i| i.duration).sum();
    let work = Work::new("join")?;
    let (ext, args, note) = join_plan(&files, &infos, &work)?;
    let dest = paths::resolve_destination(first, &output, &ext)?;
    if dest.is_skipped() {
        return Ok(FileResult::skipped(&dest, first));
    }
    let mut args = args;
    args.push(dest.path.to_string_lossy().to_string());
    if let Err(e) = media::run_ffmpeg(&ctx, 0, first, args, Some(total)).await {
        let _ = std::fs::remove_file(&dest.path);
        return Err(e);
    }
    Ok(FileResult::new(&dest.path, dest.disposition).with_note(format!("{} files, {note}", files.len())))
}

// ------------------------------------------------------------------ images

/// Images one under the other ("vertical") or side by side ("horizontal"), each scaled to the
/// first one's width (or height). PNG unless every image is a JPEG.
#[tauri::command]
pub async fn stitch_images(app: AppHandle, job_id: String, inputs: Vec<String>, direction: String, output: OutputSpec) -> AppResult<FileResult> {
    let files = paths::validate_inputs(&inputs)?;
    if files.len() < 2 {
        return Err(AppError::invalid("Select at least two images."));
    }
    let ctx = JobCtx::new(app, job_id, files.len() + 1);
    let mut images = Vec::new();
    for (i, f) in files.iter().enumerate() {
        ctx.bail_if_cancelled()?;
        ctx.emit_item(i, 0.2, f);
        images.push(super::images::decode(f).await?);
    }
    let jpeg_only = files.iter().all(|f| matches!(paths::extension(f).as_str(), "jpg" | "jpeg"));
    let canvas = stitch(&images, direction != "horizontal", !jpeg_only);
    let (cw, ch) = canvas.dimensions();
    let ext = if jpeg_only { "jpg" } else { "png" };
    let first = &files[0];
    let dest = paths::resolve_destination(first, &output, ext)?;
    if dest.is_skipped() {
        return Ok(FileResult::skipped(&dest, first));
    }
    ctx.emit_item(files.len(), 0.5, first);
    let bytes = super::images::encode(&image::DynamicImage::ImageRgba8(canvas), ext, 92).await?;
    std::fs::write(&dest.path, bytes)?;
    Ok(FileResult::new(&dest.path, dest.disposition).with_note(format!("{} images, {cw}×{ch}", files.len())))
}

/// The pictures in a column (or a row), each scaled to the first one's width (or height) and
/// the whole kept within 120 megapixels.
pub fn stitch(images: &[image::DynamicImage], vertical: bool, transparent: bool) -> image::RgbaImage {
    use image::{imageops::FilterType, DynamicImage, GenericImageView, RgbaImage};
    let Some(head) = images.first() else { return RgbaImage::new(1, 1) };
    // Everything at the first image's width (or height), within a sane total size.
    let (w0, h0) = head.dimensions();
    let mut side = if vertical { w0 } else { h0 }.max(1);
    let length = |side: u32| -> u64 {
        images
            .iter()
            .map(|img| {
                let (w, h) = img.dimensions();
                if vertical {
                    (h as u64 * side as u64).div_ceil(w.max(1) as u64)
                } else {
                    (w as u64 * side as u64).div_ceil(h.max(1) as u64)
                }
            })
            .sum()
    };
    const MAX_PIXELS: u64 = 120_000_000;
    while side > 64 && (length(side) * side as u64 > MAX_PIXELS || length(side) > 60_000) {
        side = side * 3 / 4;
    }
    let total = length(side) as u32;
    let background = if transparent { image::Rgba([0, 0, 0, 0]) } else { image::Rgba([255, 255, 255, 255]) };
    let (cw, ch) = if vertical { (side, total) } else { (total, side) };
    let mut canvas = RgbaImage::from_pixel(cw, ch, background);
    let mut at = 0i64;
    for img in images {
        let (w, h) = img.dimensions();
        let scaled: DynamicImage = if vertical && w != side {
            img.resize_exact(side, ((h as u64 * side as u64).div_ceil(w.max(1) as u64)) as u32, FilterType::Lanczos3)
        } else if !vertical && h != side {
            img.resize_exact(((w as u64 * side as u64).div_ceil(h.max(1) as u64)) as u32, side, FilterType::Lanczos3)
        } else {
            img.clone()
        };
        let rgba = scaled.to_rgba8();
        if vertical {
            image::imageops::overlay(&mut canvas, &rgba, 0, at);
            at += rgba.height() as i64;
        } else {
            image::imageops::overlay(&mut canvas, &rgba, at, 0);
            at += rgba.width() as i64;
        }
    }
    canvas
}

// ------------------------------------------------------------------ text

/// The files' text joined the way their format expects: JSON arrays become one array (other
/// JSON values a list of them), YAML documents are separated by `---`, JSON Lines and code are
/// joined line after line, prose with a blank line between files.
pub fn join_texts(ext: &str, texts: &[(String, String)]) -> AppResult<String> {
    match ext {
        "json" => {
            let mut all = Vec::new();
            for (name, text) in texts {
                let value: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{FEFF}'))
                    .map_err(|e| AppError::with_details(ErrorKind::InvalidInput, format!("“{name}” is not valid JSON."), e.to_string()))?;
                match value {
                    serde_json::Value::Array(items) => all.extend(items),
                    other => all.push(other),
                }
            }
            Ok(serde_json::to_string_pretty(&serde_json::Value::Array(all))? + "\n")
        }
        "yaml" | "yml" => Ok(texts
            .iter()
            .map(|(_, t)| {
                let t = t.trim_end();
                t.strip_prefix("---\n").unwrap_or(t).to_string()
            })
            .collect::<Vec<_>>()
            .join("\n---\n")
            + "\n"),
        "jsonl" | "ndjson" | "log" | "csv" | "tsv" => Ok(texts.iter().map(|(_, t)| t.trim_end_matches(['\n', '\r']).to_string() + "\n").collect()),
        e if super::files::kind_for_extension(e) == "code" => Ok(texts.iter().map(|(_, t)| t.trim_end().to_string()).collect::<Vec<_>>().join("\n\n") + "\n"),
        _ => Ok(texts.iter().map(|(_, t)| t.trim().to_string()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n\n") + "\n"),
    }
}

/// Join text files (text, Markdown, code, JSON, YAML) into one, of the first file's type.
#[tauri::command]
pub async fn join_text(inputs: Vec<String>, output: OutputSpec) -> AppResult<FileResult> {
    let files = paths::validate_inputs(&inputs)?;
    if files.len() < 2 {
        return Err(AppError::invalid("Select at least two files to join."));
    }
    let first = &files[0];
    let ext = paths::extension(first);
    let mut texts = Vec::new();
    for f in &files {
        let bytes = std::fs::read(f)?;
        let text = String::from_utf8(bytes).map_err(|_| AppError::invalid(format!("“{}” is not a text file.", paths::display_name(f))))?;
        texts.push((paths::display_name(f), text));
    }
    let joined = join_texts(&ext, &texts)?;
    let dest = paths::resolve_destination(first, &output, &ext)?;
    if dest.is_skipped() {
        return Ok(FileResult::skipped(&dest, first));
    }
    std::fs::write(&dest.path, joined)?;
    Ok(FileResult::new(&dest.path, dest.disposition).with_note(format!("{} files", files.len())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(name: &str, text: &str) -> (String, String) {
        (name.to_string(), text.to_string())
    }

    #[test]
    fn json_arrays_become_one_array() {
        let out = join_texts("json", &[t("a", "[1,2]"), t("b", "[3]"), t("c", "{\"x\":1}")]).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v, serde_json::json!([1, 2, 3, { "x": 1 }]));
        assert!(join_texts("json", &[t("bad", "{")]).is_err());
    }

    #[test]
    fn yaml_documents_are_separated() {
        assert_eq!(join_texts("yaml", &[t("a", "a: 1\n"), t("b", "---\nb: 2\n")]).unwrap(), "a: 1\n---\nb: 2\n");
    }

    #[test]
    fn prose_gets_a_blank_line_and_code_keeps_its_lines() {
        assert_eq!(join_texts("md", &[t("a", "# A\n"), t("b", "\nB\n")]).unwrap(), "# A\n\nB\n");
        assert_eq!(join_texts("py", &[t("a", "x = 1\n"), t("b", "y = 2")]).unwrap(), "x = 1\n\ny = 2\n");
        assert_eq!(join_texts("jsonl", &[t("a", "{}\n"), t("b", "{}")]).unwrap(), "{}\n{}\n");
    }

    #[test]
    fn audio_formats_without_an_encoder_of_their_own_become_m4a() {
        assert_eq!(audio_codec("mp3").0, "mp3");
        assert_eq!(audio_codec("wma").0, "m4a");
    }
}

#[cfg(test)]
mod real_tools;
