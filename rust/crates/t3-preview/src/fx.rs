use crate::protocol::*;
use std::time::Instant;
#[test]
fn fx() {
    let dir = std::env::var("FX").expect("FX");
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .collect();
    names.sort();
    let png = |name: String, w: u32, h: u32, mut px: Vec<u8>| {
        crate::image::swap_red_blue(&mut px);
        ::image::RgbaImage::from_raw(w, h, px)
            .unwrap()
            .save(name)
            .unwrap();
    };
    for path in names {
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        let bytes = std::fs::read(&path).unwrap();
        let at = Instant::now();
        let ext = name.rsplit('.').next().unwrap().to_owned();
        let office = matches!(ext.as_str(), "docx" | "xlsx" | "pptx");
        let opened = if office {
            crate::office::open(&name, bytes)
        } else {
            crate::sound::open(&name, bytes)
        };
        let (mut doc, mut reply) = match opened {
            Ok((d, r, _)) => (d, r),
            Err(e) => {
                println!("{name}: ERR {e:?} {:?}", at.elapsed());
                continue;
            }
        };
        if matches!(reply, Reply::Password { .. }) {
            for p in ["wrong", "open me", "standard"] {
                match doc.answer(Request::Unlock { password: p.into() }) {
                    Ok((r, _)) => {
                        println!(
                            "{name}: {p} -> {}",
                            format!("{r:?}").chars().take(200).collect::<String>()
                        );
                        if !matches!(r, Reply::Password { .. }) {
                            reply = r;
                            break;
                        }
                    }
                    Err(e) => println!("{name}: {p} ERR {e:?}"),
                }
            }
        }
        println!(
            "{name}: {:?} {}",
            at.elapsed(),
            format!("{reply:?}").chars().take(900).collect::<String>()
        );
        match reply {
            Reply::Office { pages, .. } => {
                for i in 0..pages.len() {
                    let at = Instant::now();
                    match doc.answer(Request::Page {
                        index: i,
                        width: pages[i].size[0] as u32,
                    }) {
                        Ok((Reply::Picture { width, height, .. }, px)) => {
                            println!("  page {i} {width}x{height} {:?}", at.elapsed());
                            png(format!("{dir}/out/{name}-{i}.png"), width, height, px)
                        }
                        other => println!("  page {i} {:?}", other.map(|r| r.0)),
                    }
                    let at = Instant::now();
                    if let Ok((Reply::PageText(t), _)) = doc.answer(Request::PageText { index: i })
                    {
                        println!(
                            "  text {i} {:?} runs {} links {:?}",
                            at.elapsed(),
                            t.runs.len(),
                            t.links
                        );
                        for r in t.runs.iter().take(6) {
                            println!("    {:?} {:?} {}", r.text, r.bounds, r.edges.len())
                        }
                    }
                }
            }
            Reply::Workbook { tabs, grid } => {
                println!("  {grid:?}");
                if name.starts_with("budget") {
                    for q in [
                        Request::Resize {
                            sheet: 0,
                            track: Track::Column,
                            index: 1,
                            by: 40.,
                        },
                        Request::Copy {
                            sheet: 0,
                            cells: Cells {
                                top: 1,
                                left: 0,
                                bottom: 4,
                                right: 3,
                            },
                        },
                        Request::Cell {
                            sheet: 0,
                            row: 19,
                            column: 2,
                        },
                    ] {
                        let a = doc.answer(q);
                        println!(
                            "  {:?}",
                            a.map(|(r, b)| (
                                format!("{r:?}").chars().take(300).collect::<String>(),
                                String::from_utf8_lossy(&b).into_owned()
                            ))
                        )
                    }
                }
                for t in tabs {
                    let at = Instant::now();
                    let r = doc.answer(Request::Sheet { index: t.index });
                    println!(
                        "  sheet {} {:?} {}",
                        t.name,
                        at.elapsed(),
                        r.map(|r| format!("{:?}", r.0).chars().take(300).collect::<String>())
                            .unwrap_or_else(|e| format!("{e:?}"))
                    );
                    for (k, y) in [(0, 0.), (1, 400.)] {
                        let at = Instant::now();
                        match doc.answer(Request::Frame {
                            sheet: t.index,
                            at: [0., y],
                            size: [900., 600.],
                            scale: 1.,
                        }) {
                            Ok((Reply::Frame(f), px)) => {
                                println!(
                                    "  frame {:?} {}x{} cols {} rows {} panes {:?} end {:?} links {:?}",
                                    at.elapsed(),
                                    f.width,
                                    f.height,
                                    f.columns.0.len(),
                                    f.rows.0.len(),
                                    f.panes,
                                    f.end,
                                    f.links
                                );
                                png(
                                    format!("{dir}/out/{name}-{}-{k}.png", t.index),
                                    f.width,
                                    f.height,
                                    px,
                                )
                            }
                            other => println!("  frame {:?}", other.map(|r| r.0)),
                        }
                    }
                }
            }
            Reply::Sound { rate, channels, .. } => {
                let at = Instant::now();
                let mut n = 0;
                let mut sum = 0f64;
                loop {
                    let Ok((Reply::Samples { last, .. }, b)) =
                        doc.answer(Request::Samples { from: None })
                    else {
                        panic!()
                    };
                    for s in b.chunks_exact(2) {
                        let v = f64::from(i16::from_le_bytes([s[0], s[1]]));
                        sum += v * v;
                        n += 1
                    }
                    if last {
                        break;
                    }
                }
                println!(
                    "  decoded {} s rms {:.0} in {:?}",
                    n as f64 / f64::from(rate) / f64::from(channels),
                    (sum / n as f64).sqrt(),
                    at.elapsed()
                );
                for to in [5.5, 1., 7.9] {
                    let at = Instant::now();
                    let Ok((Reply::Samples { at: a, last }, b)) =
                        doc.answer(Request::Samples { from: Some(to) })
                    else {
                        panic!()
                    };
                    println!("  seek {to} -> {a} {last} {} {:?}", b.len(), at.elapsed())
                }
            }
            _ => {}
        }
    }
}
