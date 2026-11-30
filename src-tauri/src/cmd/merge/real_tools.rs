//! The merges on real files with the real programs. Each test is skipped where its programs are
//! missing.

use super::*;
use std::io::Read;
use std::process::Command;

fn run<T>(f: impl std::future::Future<Output = T>) -> T {
    tauri::async_runtime::block_on(f)
}

fn scratch(tag: &str) -> Work {
    Work::new(&format!("test-{tag}")).unwrap()
}

fn zip_names(path: &Path) -> Vec<String> {
    let zip = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    zip.file_names().map(|n| n.unwrap().to_string()).collect()
}

fn zip_text(path: &Path, name: &str) -> String {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    let mut s = String::new();
    zip.by_name(name).unwrap().read_to_string(&mut s).unwrap();
    s
}

/// Every XML part of an Office file parses.
fn well_formed(path: &Path) {
    for name in zip_names(path) {
        if !(name.ends_with(".xml") || name.ends_with(".rels")) {
            continue;
        }
        let text = zip_text(path, &name);
        let mut reader = quick_xml::Reader::from_str(&text);
        loop {
            match reader.read_event() {
                Ok(quick_xml::events::Event::Eof) => break,
                Ok(_) => {}
                Err(e) => panic!("{name} in {} is not well-formed: {e}", path.display()),
            }
        }
    }
}

/// Pages LibreOffice renders for a file: proof the result opens and shows everything.
fn rendered_pages(soffice: &Path, file: &Path, dir: &Work, tag: &str) -> Option<usize> {
    let pdfinfo = binaries::resolve("pdfinfo")?;
    let out = dir.join(format!("render-{tag}"));
    std::fs::create_dir_all(&out).unwrap();
    let pdf = run(pdf::office_convert(None, soffice, file, "pdf", &out)).unwrap();
    let info = Command::new(pdfinfo).arg(&pdf).output().unwrap();
    String::from_utf8_lossy(&info.stdout).lines().find_map(|l| l.strip_prefix("Pages:").map(|n| n.trim().parse().unwrap()))
}

/// A deck written by Pandoc: one slide per heading, speaker notes on the first, a picture on
/// the last.
fn deck(pandoc: &Path, dir: &Work, name: &str, titles: &[&str]) -> PathBuf {
    image::RgbaImage::from_pixel(80, 60, image::Rgba([20, 120, 200, 255])).save(dir.join("pic.png")).unwrap();
    let mut md = String::new();
    for (i, t) in titles.iter().enumerate() {
        md.push_str(&format!("# {t}\n\nText of {t}.\n\n"));
        if i == 0 {
            md.push_str(&format!("::: notes\nNotes for {t}\n:::\n\n"));
        }
        if i == titles.len() - 1 {
            md.push_str("![](pic.png)\n\n");
        }
    }
    let src = dir.join(format!("{name}.md"));
    std::fs::write(&src, md).unwrap();
    let out = dir.join(format!("{name}.pptx"));
    assert!(Command::new(pandoc).arg(&src).arg("-o").arg(&out).current_dir(&dir.0).status().unwrap().success());
    out
}

fn notes_text(path: &Path) -> String {
    zip_names(path).iter().filter(|n| n.starts_with("ppt/notesSlides/notesSlide") && n.ends_with(".xml")).map(|n| zip_text(path, n)).collect()
}

#[test]
fn decks_from_the_same_template_merge_with_one_master_and_their_notes() {
    let Some(pandoc) = binaries::resolve("pandoc") else { return };
    let dir = scratch("pptx-same");
    let a = deck(&pandoc, &dir, "a", &["Alpha one", "Alpha two"]);
    let b = deck(&pandoc, &dir, "b", &["Beta one", "Beta two", "Beta three"]);
    let dest = dir.join("merged.pptx");
    let report = pptx::merge(&a, &[pptx::Source { path: b.clone(), label: "b".into() }], &dest).unwrap();
    assert_eq!(report.slides, 5);
    assert_eq!(pptx::slide_count(&dest).unwrap(), 5);
    assert_eq!(pptx::master_count(&dest), 1, "the same design is stored once");
    well_formed(&dest);
    let notes = notes_text(&dest);
    assert!(notes.contains("Notes for Alpha one") && notes.contains("Notes for Beta one"), "speaker notes travel with their slides");
    let pictures = zip_names(&dest).iter().filter(|n| n.starts_with("ppt/media/")).count();
    assert_eq!(pictures, 2, "each deck's picture");
    // Slides in order.
    let pres = zip_text(&dest, "ppt/presentation.xml");
    let ids: Vec<u64> = regex::Regex::new(r#"<p:sldId id="(\d+)""#).unwrap().captures_iter(&pres).map(|c| c[1].parse().unwrap()).collect();
    assert_eq!(ids.len(), 5);
    assert!(ids.windows(2).all(|w| w[0] < w[1]));
    if let Some(soffice) = binaries::resolve("soffice") {
        if let Some(pages) = rendered_pages(&soffice, &dest, &dir, "same") {
            assert_eq!(pages, 5);
        }
    }
}

#[test]
fn decks_with_different_designs_keep_each_design() {
    let (Some(pandoc), Some(soffice)) = (binaries::resolve("pandoc"), binaries::resolve("soffice")) else { return };
    let dir = scratch("pptx-diff");
    let a = deck(&pandoc, &dir, "a", &["First deck"]);
    // A deck LibreOffice wrote has masters of its own.
    let b_src = deck(&pandoc, &dir, "b", &["Second deck", "Second deck two"]);
    let odp_dir = dir.join("odp");
    std::fs::create_dir_all(&odp_dir).unwrap();
    let odp = run(pdf::office_convert(None, &soffice, &b_src, "odp", &odp_dir)).unwrap();
    let back_dir = dir.join("back");
    std::fs::create_dir_all(&back_dir).unwrap();
    let b = run(pdf::office_convert(None, &soffice, &odp, "pptx", &back_dir)).unwrap();
    let dest = dir.join("merged.pptx");
    pptx::merge(&a, &[pptx::Source { path: b.clone(), label: "Second".into() }], &dest).unwrap();
    assert_eq!(pptx::slide_count(&dest).unwrap(), 3);
    // The second deck's design comes along; masters none of its slides use do not.
    let masters = pptx::master_count(&dest);
    assert!(masters > pptx::master_count(&a) && masters < pptx::master_count(&a) + pptx::master_count(&b), "{masters} masters");
    well_formed(&dest);
    // Master and layout ids never repeat.
    let mut ids: Vec<String> = regex::Regex::new(r#"<p:sldMasterId id="(\d+)""#).unwrap().captures_iter(&zip_text(&dest, "ppt/presentation.xml")).map(|c| c[1].to_string()).collect();
    let layout_id = regex::Regex::new(r#"<p:sldLayoutId id="(\d+)""#).unwrap();
    for name in zip_names(&dest).iter().filter(|n| n.starts_with("ppt/slideMasters/slideMaster") && n.ends_with(".xml")) {
        ids.extend(layout_id.captures_iter(&zip_text(&dest, name)).map(|c| c[1].to_string()));
    }
    let unique: std::collections::HashSet<&String> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len(), "master and layout ids are unique: {ids:?}");
    if let Some(pages) = rendered_pages(&soffice, &dest, &dir, "diff") {
        assert_eq!(pages, 3);
    }
}

#[test]
fn a_deck_splits_into_one_deck_per_slide() {
    let Some(pandoc) = binaries::resolve("pandoc") else { return };
    let dir = scratch("pptx-split");
    let a = deck(&pandoc, &dir, "talk", &["One", "Two", "Three"]);
    let out = dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let made = pptx::split(&a, &out, "talk").unwrap();
    assert_eq!(made.len(), 3);
    assert!(made[0].ends_with("talk slide 1.pptx"));
    for (i, file) in made.iter().enumerate() {
        assert_eq!(pptx::slide_count(file).unwrap(), 1);
        well_formed(file);
        let slides = zip_names(file).iter().filter(|n| n.starts_with("ppt/slides/slide") && n.ends_with(".xml")).count();
        assert_eq!(slides, 1, "the other slides are gone from slide {}", i + 1);
    }
    assert!(notes_text(&made[0]).contains("Notes for One"));
    assert_eq!(zip_names(&made[1]).iter().filter(|n| n.starts_with("ppt/media/")).count(), 0, "no picture left over");
    assert_eq!(zip_names(&made[2]).iter().filter(|n| n.starts_with("ppt/media/")).count(), 1);
    if let Some(soffice) = binaries::resolve("soffice") {
        if let Some(pages) = rendered_pages(&soffice, &made[2], &dir, "split") {
            assert_eq!(pages, 1);
        }
    }
    assert!(pptx::split(&made[0], &out, "single").is_err(), "a single slide is not split");
}

/// A workbook with a data sheet and a sheet whose formulas read it.
fn workbook(soffice: &Path, dir: &Work, name: &str, values: [i32; 2]) -> PathBuf {
    let fods = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0" xmlns:of="urn:oasis:names:tc:opendocument:xmlns:of:1.2" office:version="1.3" office:mimetype="application/vnd.oasis.opendocument.spreadsheet">
<office:automatic-styles><style:style style:name="ce1" style:family="table-cell"><style:text-properties fo:font-weight="bold"/></style:style></office:automatic-styles>
<office:body><office:spreadsheet>
<table:table table:name="Data"><table:table-row><table:table-cell table:style-name="ce1" office:value-type="float" office:value="{a}"><text:p>{a}</text:p></table:table-cell></table:table-row><table:table-row><table:table-cell office:value-type="float" office:value="{b}"><text:p>{b}</text:p></table:table-cell></table:table-row></table:table>
<table:table table:name="Calc"><table:table-row><table:table-cell table:formula="of:=SUM([$Data.A1:.A2])*2" office:value-type="float" office:value="0"><text:p>0</text:p></table:table-cell></table:table-row></table:table>
</office:spreadsheet></office:body></office:document>"#,
        a = values[0],
        b = values[1]
    );
    let src = dir.join(format!("{name}.fods"));
    std::fs::write(&src, fods).unwrap();
    let out = dir.join(format!("xlsx-{name}"));
    std::fs::create_dir_all(&out).unwrap();
    run(pdf::office_convert(None, soffice, &src, "xlsx", &out)).unwrap()
}

fn sheet_formulas(path: &Path, sheet: &str) -> (Vec<String>, Vec<f64>) {
    use calamine::{open_workbook_auto, Data, Reader};
    let mut book = open_workbook_auto(path).unwrap();
    let formulas = book.worksheet_formula(sheet).unwrap().rows().flat_map(|r| r.to_vec()).filter(|f| !f.is_empty()).collect();
    let values = book.worksheet_range(sheet).unwrap().rows().flat_map(|r| r.to_vec()).filter_map(|d| match d {
        Data::Float(f) => Some(f),
        Data::Int(i) => Some(i as f64),
        _ => None,
    }).collect();
    (formulas, values)
}

#[test]
fn workbooks_merge_with_their_formulas_pointing_at_their_own_sheets() {
    let Some(soffice) = binaries::resolve("soffice") else { return };
    let dir = scratch("sheets-merge");
    let a = workbook(&soffice, &dir, "january", [1, 2]);
    let b = workbook(&soffice, &dir, "february", [10, 20]);
    let csv = dir.join("extra.csv");
    std::fs::write(&csv, "Name;Amount\nAna;5\n").unwrap();
    let files = vec![a, b, csv];
    let flat = run(as_flat_books(None, &soffice, &files, &dir)).unwrap();
    let books: Vec<sheets::Book> = flat.into_iter().zip(&files).map(|(xml, f)| sheets::Book { xml, label: paths::stem(f) }).collect();
    let (xml, report) = sheets::merge_books(&books).unwrap();
    assert_eq!(report.sheets, 5);
    let merged = dir.join("merged.fods");
    std::fs::write(&merged, xml).unwrap();
    let out = dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let xlsx = run(pdf::office_convert(None, &soffice, &merged, "xlsx", &out)).unwrap();

    use calamine::Reader;
    let names = calamine::open_workbook_auto(&xlsx).unwrap().sheet_names();
    assert_eq!(names, vec!["Data", "Calc", "Data (2)", "Calc (2)", "extra"]);
    let (formulas, values) = sheet_formulas(&xlsx, "Calc (2)");
    assert!(formulas[0].contains("'Data (2)'!"), "the second workbook's formula reads its own data: {formulas:?}");
    assert_eq!(values, vec![60.0], "and computes from it");
    assert_eq!(sheet_formulas(&xlsx, "Calc").1, vec![6.0]);
    let extra = sheets::read_first_sheet(&xlsx).unwrap();
    assert!(!extra.is_empty());
    let (_, extra_values) = sheet_formulas(&xlsx, "extra");
    assert_eq!(extra_values, vec![5.0], "the CSV was read with its own separator");
}

#[test]
fn a_workbook_splits_into_one_file_per_sheet() {
    let Some(soffice) = binaries::resolve("soffice") else { return };
    let dir = scratch("sheets-split");
    let book = workbook(&soffice, &dir, "report", [3, 4]);
    let xml = run(as_flat_books(None, &soffice, std::slice::from_ref(&book), &dir)).unwrap().remove(0);
    assert_eq!(sheets::sheet_names(&xml), vec!["Data", "Calc"]);
    let parts: Vec<PathBuf> = (0..2)
        .map(|k| {
            let p = dir.join(format!("report - {k}.fods"));
            std::fs::write(&p, sheets::only_sheet(&xml, k).unwrap()).unwrap();
            p
        })
        .collect();
    let out = dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let made = run(pdf::office_convert_all(None, &soffice, &parts, "xlsx", &out)).unwrap();
    use calamine::Reader;
    assert_eq!(calamine::open_workbook_auto(&made[0]).unwrap().sheet_names(), vec!["Data"]);
    assert_eq!(calamine::open_workbook_auto(&made[1]).unwrap().sheet_names(), vec!["Calc"]);
    assert_eq!(sheet_formulas(&made[0], "Data").1, vec![3.0, 4.0]);
}

fn ffmpeg(args: &[&str]) {
    let ffmpeg = binaries::resolve("ffmpeg").unwrap();
    let out = Command::new(ffmpeg).args(["-hide_banner", "-loglevel", "error", "-y"]).args(args).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

/// Plan the join, run FFmpeg on it and probe the result.
fn join(files: &[PathBuf], dir: &Work, name: &str) -> (media::MediaInfo, &'static str) {
    let infos: Vec<media::MediaInfo> = files.iter().map(|f| run(media::probe(f)).unwrap()).collect();
    let (ext, mut args, note) = join_plan(files, &infos, dir).unwrap();
    let dest = dir.join(format!("{name}.{ext}"));
    args.push(dest.to_string_lossy().to_string());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    ffmpeg(&refs);
    (run(media::probe(&dest)).unwrap(), note)
}

#[test]
fn audio_files_join_whatever_their_format() {
    if binaries::resolve("ffmpeg").is_none() || binaries::resolve("ffprobe").is_none() {
        return;
    }
    let dir = scratch("join-audio");
    let a = dir.join("a.mp3");
    let b = dir.join("b.wav");
    ffmpeg(&["-f", "lavfi", "-i", "sine=frequency=440:duration=1", a.to_str().unwrap()]);
    ffmpeg(&["-f", "lavfi", "-i", "sine=frequency=660:duration=2", "-ar", "22050", "-ac", "1", b.to_str().unwrap()]);
    let (info, note) = join(&[a.clone(), b], &dir, "mixed");
    assert!(note.contains("re-encoded"));
    assert!((info.duration.unwrap() - 3.0).abs() < 0.2, "{:?}", info.duration);
    assert_eq!(info.audio.unwrap().codec, "mp3");
    let (info, note) = join(&[a.clone(), a], &dir, "same");
    assert!(note.contains("without re-encoding"));
    assert!((info.duration.unwrap() - 2.0).abs() < 0.2);
}

#[test]
fn videos_of_different_sizes_join_into_one() {
    if binaries::resolve("ffmpeg").is_none() || binaries::resolve("ffprobe").is_none() {
        return;
    }
    let dir = scratch("join-video");
    let a = dir.join("a.mp4");
    let b = dir.join("b.mov");
    ffmpeg(&["-f", "lavfi", "-i", "testsrc=size=640x360:rate=25:duration=2", "-f", "lavfi", "-i", "sine=duration=2", "-shortest", "-pix_fmt", "yuv420p", a.to_str().unwrap()]);
    ffmpeg(&["-f", "lavfi", "-i", "testsrc=size=320x240:rate=30:duration=1", "-pix_fmt", "yuv420p", b.to_str().unwrap()]);
    let (info, note) = join(&[a.clone(), b], &dir, "joined");
    assert!(note.contains("re-encoded"));
    let v = info.video.unwrap();
    assert_eq!((v.width, v.height), (Some(640), Some(360)), "the first video's size");
    assert!(info.audio.is_some(), "the silent clip got silence, the sound stays");
    assert!((info.duration.unwrap() - 3.0).abs() < 0.3, "{:?}", info.duration);
    let (info, note) = join(&[a.clone(), a], &dir, "copied");
    assert!(note.contains("without re-encoding"));
    assert!((info.duration.unwrap() - 4.0).abs() < 0.3);
}

#[test]
fn a_video_and_a_song_are_refused_together() {
    let infos = vec![
        media::MediaInfo { video: Some(media::StreamInfo::default()), ..Default::default() },
        media::MediaInfo { audio: Some(media::StreamInfo::default()), ..Default::default() },
    ];
    let dir = scratch("join-refuse");
    assert!(join_plan(&[PathBuf::from("/x/a.mp4"), PathBuf::from("/x/b.mp3")], &infos, &dir).is_err());
}

#[test]
fn images_stitch_at_the_first_ones_size() {
    let wide = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(100, 50, image::Rgba([255, 0, 0, 255])));
    let square = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(50, 50, image::Rgba([0, 0, 255, 255])));
    let tall = stitch(&[wide.clone(), square.clone()], true, true);
    assert_eq!(tall.dimensions(), (100, 150));
    assert_eq!(tall.get_pixel(50, 10)[0], 255);
    assert_eq!(tall.get_pixel(50, 120)[2], 255);
    let row = stitch(&[wide, square], false, false);
    assert_eq!(row.dimensions(), (150, 50));
}

/// For checking a merge by hand in PowerPoint or Excel:
/// `TOOLBOX_DECKS="a.pptx\nb.pptx" TOOLBOX_DECKS_OUT=merged.pptx cargo test merge_named -- --ignored`
#[test]
#[ignore]
fn merge_named_decks() {
    let inputs: Vec<PathBuf> = std::env::var("TOOLBOX_DECKS").unwrap().lines().map(PathBuf::from).collect();
    let out = PathBuf::from(std::env::var("TOOLBOX_DECKS_OUT").unwrap());
    let rest: Vec<pptx::Source> = inputs[1..].iter().map(|p| pptx::Source { path: p.clone(), label: paths::stem(p) }).collect();
    println!("{:?}", pptx::merge(&inputs[0], &rest, &out).unwrap());
    if let Ok(dir) = std::env::var("TOOLBOX_SPLIT_DIR") {
        println!("{:?}", pptx::split(&out, Path::new(&dir), "merged").unwrap());
    }
}

/// `TOOLBOX_BOOKS="a.xlsx\nb.csv" TOOLBOX_BOOKS_OUT=merged.xlsx cargo test merge_named_books -- --ignored`
#[test]
#[ignore]
fn merge_named_books() {
    let soffice = binaries::resolve("soffice").unwrap();
    let files: Vec<PathBuf> = std::env::var("TOOLBOX_BOOKS").unwrap().lines().map(PathBuf::from).collect();
    let out = PathBuf::from(std::env::var("TOOLBOX_BOOKS_OUT").unwrap());
    let dir = scratch("named-books");
    let flat = run(as_flat_books(None, &soffice, &files, &dir)).unwrap();
    let books: Vec<sheets::Book> = flat.into_iter().zip(&files).map(|(xml, f)| sheets::Book { xml, label: paths::stem(f) }).collect();
    let (xml, report) = sheets::merge_books(&books).unwrap();
    println!("{report:?}");
    let merged = dir.join("merged.fods");
    std::fs::write(&merged, xml).unwrap();
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let made = run(pdf::office_convert(None, &soffice, &merged, "xlsx", &out_dir)).unwrap();
    std::fs::copy(made, out).unwrap();
}

/// `TOOLBOX_TABLES="a.xlsx\nb.csv" TOOLBOX_TABLES_OUT=stacked.xlsx cargo test stack_named -- --ignored`
#[test]
#[ignore]
fn stack_named_tables() {
    let files: Vec<PathBuf> = std::env::var("TOOLBOX_TABLES").unwrap().lines().map(PathBuf::from).collect();
    let tables: Vec<sheets::Table> = files
        .iter()
        .map(|f| {
            if paths::extension(f) == "csv" {
                let csv = sheets::read_csv(f).unwrap();
                sheets::csv_table(&csv.rows, csv.delimiter)
            } else {
                sheets::read_first_sheet(f).unwrap()
            }
        })
        .collect();
    let (table, how) = sheets::stack(&tables);
    println!("{how:?} {} rows", table.len());
    sheets::write_xlsx(Path::new(&std::env::var("TOOLBOX_TABLES_OUT").unwrap()), "Combined", &table, how != sheets::Stacking::Plain).unwrap();
}
