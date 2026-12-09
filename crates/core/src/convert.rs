//! Series folder → XTC/XTCH or CBZ file.

use crate::container::{Chapter, Meta, XtcWriter};
use crate::dither::quantize;
use crate::input::{discover, read_bytes, Source};
use crate::layout::layout;
use crate::pack::{pack, page_size, Depth, Levels};
use crate::settings::Settings;
use crate::tone::{crop, decode_gray, tone};
use rayon::prelude::*;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

pub struct Report {
    pub pages_written: u32,
    /// (source, error)
    pub skipped: Vec<(String, String)>,
}

fn describe(src: &Source) -> String {
    match src {
        Source::File(p) => p.display().to_string(),
        Source::Zip { archive, entry } => format!("{}:{entry}", archive.display()),
    }
}

/// One source image → its output pages, exactly as the e-reader will show them.
pub fn render(src: &Source, is_cover: bool, s: &Settings) -> anyhow::Result<Vec<Levels>> {
    let mut img = crop(&decode_gray(&read_bytes(src)?)?, s);
    tone(&mut img, s);
    Ok(layout(img, is_cover, s)
        .iter()
        .map(|p| quantize(p, s.depth, s.dither, s.dither_strength.clamp(0.0, 1.0)))
        .collect())
}

/// One source image → its encoded output pages: packed XTG/XTH, or JPEG for CBZ.
fn process(src: &Source, is_cover: bool, s: &Settings) -> anyhow::Result<Vec<Vec<u8>>> {
    render(src, is_cover, s)?.iter().map(encode).collect()
}

fn encode(l: &Levels) -> anyhow::Result<Vec<u8>> {
    if l.depth != Depth::Gray {
        return Ok(pack(l));
    }
    let mut jpg = vec![];
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpg, 90).encode(&l.px, l.width as u32, l.height as u32, image::ExtendedColorType::L8)?;
    Ok(jpg)
}

/// `<parent>/<folder name or file stem>.xtc|.xtch|.cbz` (no `with_extension`: "Vol. 2" must stay intact).
pub fn default_output(input: &Path, depth: Depth) -> PathBuf {
    let ext = match depth {
        Depth::One => "xtc",
        Depth::Two => "xtch",
        Depth::Gray => "cbz",
    };
    let name = if input.is_file() { input.file_stem() } else { input.file_name() };
    let name = name.map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "output".into());
    // "Vol 1.cbz" in must not become "Vol 1.cbz" out
    let suffix = if depth == Depth::Gray && input.is_file() { " (Suri)" } else { "" };
    input.parent().unwrap_or(Path::new(".")).join(format!("{name}{suffix}.{ext}"))
}

enum Sink {
    /// packed pages, copied into the XTC after the page count is known
    Xtc(BufWriter<File>),
    Cbz(ZipWriter<BufWriter<File>>),
}

fn sibling(out: &Path, suffix: &str) -> PathBuf {
    let mut p = out.as_os_str().to_owned();
    p.push(suffix);
    PathBuf::from(p)
}

/// Source images converted in parallel at a time; their encoded pages are all that's held in memory.
const BATCH: usize = 64;

/// Converts in two passes so memory stays bounded by one `BATCH`: pages go to a temp file
/// (page count is only known after layout), then header + tables + pages go to `<out>.part`,
/// which is renamed to `out` only on success. CBZ pages stream straight into `<out>.part`.
/// `only`: indices into `discover(input).chapters` to keep (None = all); the first kept page is the cover.
pub fn convert(input: &Path, out: &Path, s: &Settings, only: Option<&[usize]>, progress: &(dyn Fn(usize, usize) + Sync)) -> anyhow::Result<Report> {
    let same = input.canonicalize().ok().is_some_and(|i| out.canonicalize().ok() == Some(i));
    anyhow::ensure!(!same, "the output would overwrite the input {}", input.display());
    let mut series = discover(input)?;
    if let Some(keep) = only {
        let all = std::mem::take(&mut series.chapters);
        series.chapters = all.into_iter().enumerate().filter(|(i, _)| keep.contains(i)).map(|(_, c)| c).collect();
        anyhow::ensure!(!series.chapters.is_empty(), "no chapters selected");
    }
    let (pages_tmp, part) = (sibling(out, ".pages"), sibling(out, ".part"));
    let cbz = s.depth == Depth::Gray;
    let result = (|| {
        let total: usize = series.chapters.iter().map(|c| c.pages.len()).sum();
        let done = AtomicUsize::new(0);
        let mut sink = if cbz {
            Sink::Cbz(ZipWriter::new(BufWriter::new(File::create(&part)?)))
        } else {
            Sink::Xtc(BufWriter::new(File::create(&pages_tmp)?))
        };
        let (mut written, mut skipped, mut chapters) = (0u32, series.skipped.clone(), vec![]);
        for (ci, ch) in series.chapters.iter().enumerate() {
            let start = written + 1;
            // batches, not whole chapters: a single CBZ is one chapter and can be a 1,000-page omnibus
            for (bi, batch) in ch.pages.chunks(BATCH).enumerate() {
                let results: Vec<_> = batch
                    .par_iter()
                    .enumerate()
                    .map(|(pi, src)| {
                        // a panic in one page (decoder bug, odd input) must not kill the series
                        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| process(src, ci == 0 && bi == 0 && pi == 0, s)))
                            .unwrap_or_else(|_| Err(anyhow::anyhow!("crashed while processing this image")));
                        progress(done.fetch_add(1, Ordering::Relaxed) + 1, total);
                        r
                    })
                    .collect();
                for (src, r) in batch.iter().zip(results) {
                    match r {
                        Ok(pages) => {
                            for p in pages {
                                written += 1;
                                match &mut sink {
                                    Sink::Xtc(tmp) => tmp.write_all(&p)?,
                                    Sink::Cbz(z) => {
                                        // JPEG is already compressed; readers sort entries by name
                                        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
                                        z.start_file(format!("{written:05}.jpg"), opts)?;
                                        z.write_all(&p)?;
                                    }
                                }
                            }
                        }
                        Err(e) => skipped.push((describe(src), e.to_string())),
                    }
                }
            }
            if !cbz && written >= start {
                anyhow::ensure!(written <= u16::MAX as u32, "more than 65535 pages; split the series into volumes");
                chapters.push(Chapter { name: ch.name.clone(), start: start as u16, end: written as u16 });
            }
        }
        anyhow::ensure!(written > 0, "no pages could be converted");
        match sink {
            Sink::Cbz(z) => z.finish()?.into_inner().map_err(|e| e.into_error())?.sync_all()?,
            Sink::Xtc(tmp) => {
                drop(tmp);
                let meta = Meta { title: s.title.clone().unwrap_or_else(|| series.title.clone()), author: s.author.clone() };
                let mut w = XtcWriter::new(BufWriter::new(File::create(&part)?), s.depth, s.width, s.height, written, &meta, &chapters)?;
                let mut pages = BufReader::new(File::open(&pages_tmp)?);
                let mut buf = vec![0u8; page_size(s.width, s.height, s.depth)];
                for _ in 0..written {
                    pages.read_exact(&mut buf)?;
                    w.push_packed(&buf)?;
                }
                w.finish()?.into_inner().map_err(|e| e.into_error())?.sync_all()?;
            }
        }
        std::fs::rename(&part, out)?;
        Ok(Report { pages_written: written, skipped })
    })();
    let _ = std::fs::remove_file(&pages_tmp);
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::read_xtc;
    use crate::input::tests::tmp_dir;
    use image::{GrayImage, Luma};

    fn img(path: &Path, w: u32, h: u32) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        GrayImage::from_fn(w, h, |x, _| Luma([if x % 7 == 0 { 0 } else { 255 }])).save(path).unwrap();
    }

    fn fixture(name: &str) -> std::path::PathBuf {
        let d = tmp_dir(name).join("Series");
        for n in ["1.png", "2.png", "3.png"] {
            img(&d.join("Chapter 1").join(n), 40, 60);
        }
        img(&d.join("Chapter 2").join("1.png"), 40, 60);
        img(&d.join("Chapter 2").join("2.png"), 120, 60); // wide spread
        img(&d.join("Chapter 2").join("3.png"), 40, 60);
        d
    }

    #[test]
    fn converts_synthetic_series() {
        let d = fixture("conv");
        let out = d.parent().unwrap().join("Series.xtch");
        let r = convert(&d, &out, &Settings::default(), None, &|_, _| {}).unwrap();
        // default spread = Both: the wide page becomes rotated + 2 halves
        assert_eq!((r.pages_written, r.skipped.len()), (8, 0));
        let f = read_xtc(&out).unwrap();
        assert_eq!((f.page_count, f.title.as_str()), (8, "Series"));
        let ch: Vec<_> = f.chapters.iter().map(|c| (c.name.as_str(), c.start, c.end)).collect();
        assert_eq!(ch, [("Chapter 1", 1, 3), ("Chapter 2", 4, 8)]);
        let p = crate::container::read_page(&out, 7).unwrap();
        assert_eq!((p.width, p.height), (480, 800));
        assert!(!out.with_extension("xtch.part").exists());
    }

    #[test]
    fn corrupt_image_is_skipped() {
        let d = fixture("corrupt");
        std::fs::write(d.join("Chapter 1").join("2.png"), b"not a png").unwrap();
        let out = d.parent().unwrap().join("Series.xtch");
        let r = convert(&d, &out, &Settings::default(), None, &|_, _| {}).unwrap();
        assert_eq!(r.skipped.len(), 1);
        assert!(r.skipped[0].0.contains("2.png"));
        assert_eq!(read_xtc(&out).unwrap().page_count, 7);
    }

    #[test]
    fn failed_run_leaves_no_output() {
        let d = fixture("fail");
        let out = d.parent().unwrap().join("missing-dir").join("Series.xtch");
        assert!(convert(&d, &out, &Settings::default(), None, &|_, _| {}).is_err());
        assert!(!out.exists());
    }

    #[test]
    fn panic_in_a_page_is_contained_and_cleaned_up() {
        let d = fixture("panic");
        let out = d.parent().unwrap().join("Series.xtch");
        let mut s = Settings::default();
        s.margin_crop_h_pct = 100.0; // used to panic inside crop
        let r = std::panic::catch_unwind(|| convert(&d, &out, &s, None, &|_, _| {}));
        assert!(r.is_ok(), "convert must not panic");
        assert!(!sibling(&out, ".pages").exists() && !sibling(&out, ".part").exists());
    }

    #[test]
    fn corrupt_cbz_chapter_is_skipped() {
        let d = fixture("badcbz");
        std::fs::write(d.join("Chapter 3.cbz"), b"not a zip").unwrap();
        let out = d.parent().unwrap().join("Series.xtch");
        let r = convert(&d, &out, &Settings::default(), None, &|_, _| {}).unwrap();
        assert_eq!(r.pages_written, 8);
        assert!(r.skipped.iter().any(|(src, _)| src.contains("Chapter 3.cbz")));
    }

    #[test]
    fn default_output_keeps_dots_in_folder_names() {
        let p = Path::new(r"C:\Mangas\Vol. 2");
        assert_eq!(default_output(p, crate::pack::Depth::Two), Path::new(r"C:\Mangas\Vol. 2.xtch"));
    }

    #[test]
    fn default_output_for_cbz_uses_stem() {
        let d = tmp_dir("defout");
        let f = d.join("Vol 1.cbz");
        std::fs::write(&f, b"").unwrap();
        assert_eq!(default_output(&f, crate::pack::Depth::One), d.join("Vol 1.xtc"));
    }

    #[test]
    fn converts_only_picked_chapters() {
        let d = fixture("pick");
        let out = d.parent().unwrap().join("Series.xtch");
        // chapter 2 alone: 1 + (rotated + 2 halves) + 1 pages, and its first page is now the cover
        assert_eq!(convert(&d, &out, &Settings::default(), Some(&[1]), &|_, _| {}).unwrap().pages_written, 5);
        let ch: Vec<_> = read_xtc(&out).unwrap().chapters.into_iter().map(|c| (c.name, c.start, c.end)).collect();
        assert_eq!(ch, [("Chapter 2".to_string(), 1, 5)]);
        assert!(convert(&d, &out, &Settings::default(), Some(&[]), &|_, _| {}).is_err());
    }

    #[test]
    fn converts_series_to_cbz() {
        let d = fixture("cbz");
        let mut s = Settings::default();
        (s.depth, s.width, s.height) = (Depth::Gray, 600, 800);
        let out = default_output(&d, s.depth);
        assert_eq!(out.file_name().unwrap(), "Series.cbz");
        assert_eq!(convert(&d, &out, &s, None, &|_, _| {}).unwrap().pages_written, 8);
        let mut z = zip::ZipArchive::new(File::open(&out).unwrap()).unwrap();
        assert_eq!(z.len(), 8);
        let mut jpg = vec![];
        z.by_name("00008.jpg").unwrap().read_to_end(&mut jpg).unwrap();
        let page = image::load_from_memory(&jpg).unwrap();
        assert_eq!((page.width(), page.height(), page.color()), (600, 800, image::ColorType::L8));
        assert!(!sibling(&out, ".part").exists());
    }

    #[test]
    fn cbz_output_never_overwrites_cbz_input() {
        let d = tmp_dir("cbzin");
        let f = d.join("Vol 1.cbz");
        std::fs::write(&f, b"original").unwrap();
        assert_eq!(default_output(&f, Depth::Gray), d.join("Vol 1 (Suri).cbz"));
        let s = Settings { depth: Depth::Gray, ..Settings::default() };
        assert!(convert(&f, &f, &s, None, &|_, _| {}).is_err());
        assert_eq!(std::fs::read(&f).unwrap(), b"original");
    }

    #[test]
    fn render_returns_screen_sized_levels() {
        let d = fixture("render");
        let src = Source::File(d.join("Chapter 2").join("2.png")); // wide
        let pages = render(&src, false, &Settings::default()).unwrap();
        assert_eq!(pages.len(), 3);
        assert!(pages.iter().all(|p| (p.width, p.height) == (480, 800)));
    }

    #[test]
    fn chapter_longer_than_a_batch_stays_whole_and_in_order() {
        let d = tmp_dir("batch").join("Series");
        let n = BATCH + 2;
        for i in 1..=n {
            // the second batch opens with a wide page: 3 pages if split, 1 if wrongly treated as the cover
            img(&d.join("Ch").join(format!("{i}.png")), if i == BATCH + 1 { 120 } else { 40 }, 60);
        }
        let out = d.parent().unwrap().join("Series.xtc");
        assert_eq!(convert(&d, &out, &Settings::default(), None, &|_, _| {}).unwrap().pages_written, n as u32 + 2);
        let ch: Vec<_> = read_xtc(&out).unwrap().chapters.into_iter().map(|c| (c.start, c.end)).collect();
        assert_eq!(ch, [(1, n as u16 + 2)]);
    }

    #[test]
    fn progress_reaches_total() {
        let d = fixture("progress");
        let out = d.parent().unwrap().join("Series.xtc");
        let last = std::sync::Mutex::new((0, 0));
        convert(&d, &out, &Settings::default(), None, &|i, n| *last.lock().unwrap() = (i, n)).unwrap();
        assert_eq!(*last.lock().unwrap(), (6, 6));
    }
}
