//! Stress runs over the data side of the browser at its largest realistic load. Never run by
//! `cargo test`; one at a time, each in its own process, by docs/scripts/stress.sh:
//! `<test exe> --ignored --exact stress::<name> --nocapture`. Every measurement is one
//! `PERF {json}` line.

use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::adblock::Blocklist;
use crate::import::{self, BrowserKind, ImportedLogin, Profile, Selection};
use crate::storage::{self, Bookmarks, FolderEntry, History};

const BOOKMARKS: usize = 5_000;
const HISTORY: usize = 5_000;
const IMPORT_HISTORY: usize = 20_000;

fn dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("litebrowser-stress-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Private bytes now and the highest working set so far, in MB.
#[cfg(windows)]
fn memory() -> (u64, u64) {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    let mut counters = PROCESS_MEMORY_COUNTERS::default();
    unsafe {
        let _ = GetProcessMemoryInfo(
            windows::Win32::System::Threading::GetCurrentProcess(),
            &mut counters,
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        );
    }
    ((counters.PagefileUsage >> 20) as u64, (counters.PeakWorkingSetSize >> 20) as u64)
}

#[cfg(not(windows))]
fn memory() -> (u64, u64) {
    (0, 0)
}

/// Runs `f` `times` times and prints the median and worst single run.
fn perf<T>(item: &str, load: &str, times: usize, mut f: impl FnMut() -> T) -> T {
    let mut last = None;
    let mut ms: Vec<f64> = (0..times)
        .map(|_| {
            let t = Instant::now();
            last = Some(std::hint::black_box(f()));
            t.elapsed().as_secs_f64() * 1000.0
        })
        .collect();
    ms.sort_by(f64::total_cmp);
    let (private_mb, peak_mb) = memory();
    println!(
        "PERF {{\"item\":\"{item}\",\"load\":\"{load}\",\"n\":{times},\"median_ms\":{:.3},\"max_ms\":{:.3},\"private_mb\":{private_mb},\"peak_mb\":{peak_mb}}}",
        ms[ms.len() / 2],
        ms[ms.len() - 1]
    );
    last.unwrap()
}

fn page(i: usize) -> (String, String) {
    (
        format!("https://site{}.example.com/articles/2026/{i}/a-fairly-long-slug-about-topic-{i}?ref=home", i % 3_000),
        format!("第 {i} 篇文章：Some Reasonably Long Page Title About Topic {i} - Site {}", i % 3_000),
    )
}

fn bookmarks(dir: &Path, count: usize) -> Bookmarks {
    let mut b = Bookmarks::load(&dir.join("bookmarks.json"));
    for i in 0..count {
        let (url, title) = page(i);
        let folder = match i % 10 {
            0 => String::new(),
            _ => format!("資料夾 {}/子資料夾 {}", i % 50, i % 500),
        };
        b.add(&url, &title, &folder);
    }
    b
}

fn history(dir: &Path, count: usize) -> History {
    let entries: Vec<storage::HistoryEntry> = (0..count)
        .map(|i| {
            let (url, title) = page(i + 100_000);
            storage::HistoryEntry { url, title, last_visit: 1_780_000_000 - i as u64 * 60, visits: 1 + (i % 7) as u32 }
        })
        .collect();
    let path = dir.join("history.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&entries).unwrap()).unwrap();
    History::load(&path)
}

#[test]
#[ignore]
fn store() {
    let dir = dir("store");
    let mut b = bookmarks(&dir, BOOKMARKS);
    perf("bookmarks: save", "5,000", 5, || {
        b.update(0, "x", "https://x.example/", "");
        b.save_if_dirty()
    });
    perf("bookmarks: load", "5,000", 5, || Bookmarks::load(&dir.join("bookmarks.json")).items().len());
    perf("bookmarks: bar entries", "5,000 in 550 folders", 9, || b.folder_entries("").len());
    perf("bookmarks: every folder's entries (menus)", "5,000 in 550 folders", 3, || {
        fn walk(b: &Bookmarks, entries: Vec<FolderEntry>) -> usize {
            entries
                .into_iter()
                .map(|e| match e {
                    FolderEntry::Bookmark(_) => 1,
                    FolderEntry::Folder(path, _) => walk(b, b.folder_entries(&path)),
                })
                .sum()
        }
        walk(&b, b.folder_entries(""))
    });
    perf("bookmarks: sort by name", "5,000 in 550 folders", 3, || b.sort_by_name(""));

    let mut h = history(&dir, HISTORY);
    perf("history: load", "5,000", 5, || History::load(&dir.join("history.json")).items().len());
    let mut i = 0;
    perf("history: record a new page", "5,000", 500, || {
        i += 1;
        let (url, title) = page(900_000 + i);
        h.record(&url, &title, 1_790_000_000 + i as u64);
    });
    let oldest = h.items().last().unwrap().url.clone();
    let mut n = 0;
    perf("history: title change of an old page", "5,000", 500, || {
        n += 1;
        h.update_title(&oldest, &format!("title {n}"));
    });
    perf("history: save", "5,000", 5, || {
        h.record("https://again.example/", "again", 1_800_000_000);
        h.save_if_dirty()
    });
    perf("history: search page, every entry matches late", "5,000", 9, || h.search("no such words", 300).len());

    let open: Vec<(u64, String, String)> = (0..300).map(|i| (i, page(i as usize).1, page(i as usize).0)).collect();
    let open: Vec<(u64, &str, &str)> = open.iter().map(|(id, t, u)| (*id, t.as_str(), u.as_str())).collect();
    for query in ["a", "topic 4", "no such words anywhere"] {
        perf(&format!("address bar: suggestions for '{query}'"), "300 tabs + 5,000 + 5,000", 21, || {
            storage::suggestions(query, &open, &b, &h, "https://www.google.com/search?q={}", 8).len()
        });
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A Chrome profile: 5,000 bookmarks, 20,000 visited pages, and an icon database holding three
/// sizes for each page, as Chrome's does.
fn chrome_profile(dir: &Path) -> Profile {
    let mut children = Vec::new();
    for f in 0..500 {
        let urls: Vec<_> = (0..BOOKMARKS / 500)
            .map(|k| {
                let (url, title) = page(f * 10 + k);
                serde_json::json!({ "type": "url", "name": title, "url": url })
            })
            .collect();
        children.push(serde_json::json!({ "type": "folder", "name": format!("資料夾 {f}"), "children": urls }));
    }
    let roots = serde_json::json!({ "roots": { "bookmark_bar": { "type": "folder", "name": "bar", "children": children } } });
    std::fs::write(dir.join("Bookmarks"), roots.to_string()).unwrap();

    let conn = rusqlite::Connection::open(dir.join("History")).unwrap();
    conn.execute_batch("CREATE TABLE urls(url TEXT, title TEXT, visit_count INT, last_visit_time INT, hidden INT); BEGIN").unwrap();
    for i in 0..IMPORT_HISTORY {
        let (url, title) = page(i);
        conn.execute(
            "INSERT INTO urls VALUES(?1, ?2, 3, ?3, 0)",
            rusqlite::params![url, title, 13_400_000_000_000_000i64 + i as i64 * 60_000_000],
        )
        .unwrap();
    }
    conn.execute_batch("COMMIT").unwrap();

    let conn = rusqlite::Connection::open(dir.join("Favicons")).unwrap();
    conn.execute_batch(
        "CREATE TABLE icon_mapping(id INTEGER PRIMARY KEY, page_url TEXT, icon_id INT);
         CREATE TABLE favicon_bitmaps(id INTEGER PRIMARY KEY, icon_id INT, image_data BLOB, width INT);
         CREATE INDEX b ON favicon_bitmaps(icon_id); BEGIN",
    )
    .unwrap();
    for icon in 0..3_000 {
        for (width, bytes) in [(16, 700), (32, 1_800), (64, 4_500)] {
            conn.execute(
                "INSERT INTO favicon_bitmaps(icon_id, image_data, width) VALUES(?1, ?2, ?3)",
                rusqlite::params![icon, icon_png(width, bytes), width],
            )
            .unwrap();
        }
    }
    for i in 0..IMPORT_HISTORY {
        conn.execute("INSERT INTO icon_mapping(page_url, icon_id) VALUES(?1, ?2)", rusqlite::params![page(i).0, (i % 3_000) as i64]).unwrap();
    }
    conn.execute_batch("COMMIT").unwrap();
    Profile { kind: BrowserKind::Chrome, name: "stress".into(), dir: dir.to_path_buf() }
}

#[cfg(windows)]
fn icon_png(size: u32, _bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, size, size);
    encoder.set_color(png::ColorType::Rgba);
    let mut writer = encoder.write_header().unwrap();
    // Noise in the low bits, so it compresses about as badly as a real icon.
    let pixels: Vec<u8> = (0..size * size * 4).map(|i| if i % 4 == 3 { 255 } else { (i.wrapping_mul(2_654_435_761) >> 27) as u8 }).collect();
    writer.write_image_data(&pixels).unwrap();
    writer.finish().unwrap();
    out
}

#[cfg(not(windows))]
fn icon_png(_size: u32, bytes: usize) -> Vec<u8> {
    vec![7; bytes]
}

#[test]
#[ignore]
fn import_profile() {
    let dir = dir("import");
    let profile = chrome_profile(&dir);
    let what = Selection { bookmarks: true, history: true };
    let data = perf("import: read a Chrome profile", "5,000 bookmarks, 20,000 pages, 60,000 icon rows", 1, || {
        import::read_profile(&profile, what, &dir.join("scratch"))
    });
    assert!(data.errors.is_empty(), "{:?}", data.errors);
    let mut hosts: std::collections::HashSet<String> = data.bookmarks.iter().filter_map(|b| crate::url_input::host_of(&b.url)).collect();
    let icons = perf("import: icons for the bookmarks", "3,000 hosts, 60,000 icon rows", 1, || {
        let mut bytes = 0;
        import::read_icons(&profile, &dir.join("scratch"), std::mem::take(&mut hosts), |_, png| {
            bytes += png.len();
            true
        });
        bytes
    });
    println!("icon bytes: {icons}");
    let mut b = Bookmarks::load(&dir.join("bookmarks.json"));
    let mut h = history(&dir, HISTORY);
    let again = data.bookmarks.clone();
    let mut batches = [again, data.bookmarks];
    perf("import: merge into bookmarks", "5,000 into 0", 1, || b.import(std::mem::take(&mut batches[0])));
    perf("import: merge into bookmarks again", "5,000 into the same 5,000", 1, || b.import(std::mem::take(&mut batches[1])));
    let mut visits = data.history;
    perf("import: merge into history", "20,000 into 5,000", 1, || h.import(std::mem::take(&mut visits), 0));
    println!("newest after import: {}, oldest: {}", h.items()[0].last_visit, h.items().last().unwrap().last_visit);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore]
fn passwords() {
    let dir = dir("pw");
    let logins: Vec<ImportedLogin> = (0..3_000)
        .map(|i| ImportedLogin { origin: page(i).0, username: format!("user{i}@example.com"), password: format!("p,\"{i}\"-secret") })
        .collect();
    let mut csv = String::from("name,url,username,password,note\n");
    for l in &logins {
        csv.push_str(&format!("site,{},{},\"{}\",\n", l.origin, l.username, l.password.replace('"', "\"\"")));
    }
    std::fs::write(dir.join("pw.csv"), csv).unwrap();
    let parsed = perf("passwords: parse the CSV", "3,000", 3, || import::csv::read_logins_file(&dir.join("pw.csv")).unwrap());
    assert_eq!(parsed.len(), 3_000);
    let db = dir.join("Login Data");
    import::login_db::create_test_logins_table(&rusqlite::Connection::open(&db).unwrap());
    let applied = perf("passwords: write into WebView2's store (at startup)", "3,000", 1, || {
        import::login_db::apply(&db, &[7; 32], &parsed).unwrap()
    });
    assert_eq!(applied.added, 3_000);
    perf("passwords: open the page", "3,000", 3, || import::login_db::read(&db).unwrap().len());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore]
fn blocklist() {
    let dir = dir("block");
    let path = dir.join("blocklist.txt");
    let text: String = (0..100_000).map(|i| format!("0.0.0.0 ads{i}.tracker{}.example.com\n", i % 5_000)).collect();
    std::fs::write(&path, text).unwrap();
    let list = perf("blocklist: load", "100,000 hosts lines", 3, || Blocklist::load(&path));
    perf("blocklist: filter patterns (each new page view)", "100,000", 3, || list.filter_patterns().len());
    perf("blocklist: 1,000 lookups", "100,000", 5, || {
        (0..1_000).filter(|i| list.is_blocked_url(&format!("https://x.ads{i}.tracker{i}.example.com/pixel.gif?a=1"))).count()
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore]
fn extension_unpack() {
    use std::io::Write;
    let dir = dir("crx");
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    zip.start_file("manifest.json", options).unwrap();
    zip.write_all(b"{\"name\":\"stress\"}").unwrap();
    for i in 0..2_000 {
        zip.start_file(format!("assets/{}/f{i}.js", i % 40), options).unwrap();
        zip.write_all(format!("console.log({i});\n").repeat(1_000).as_bytes()).unwrap();
    }
    let bytes = zip.finish().unwrap().into_inner();
    perf("extension: unpack", "2,000 files, 38 MB", 1, || crate::crx::unpack(&bytes, &dir.join("ext")).unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore]
fn mcp_and_log() {
    use std::io::{Read, Write};
    let html = "<div class=\"row\">一些內容 some text</div>\n".repeat(400_000);
    let mb = html.len() >> 20;
    let addr = crate::mcp::serve(
        "127.0.0.1:0".parse().unwrap(),
        "t".into(),
        std::sync::Arc::new(move |_| Ok(serde_json::Value::String(html.clone()))),
    )
    .unwrap();
    let call = |body: &str| {
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        write!(s, "POST /mcp/t HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        out.len()
    };
    let got = perf("mcp: get_page_html", &format!("{mb} MB page"), 3, || {
        call(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get_page_html","arguments":{}}}"#)
    });
    println!("response bytes: {got}");
    perf("mcp: ping", "one request", 200, || call(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#));

    let dir = dir("log");
    crate::logging::init(&dir.join("s.log"));
    crate::logging::set_level(crate::logging::Level::Trace);
    perf("log: 1,000 trace lines", "file on disk, rolls at 4 MB", 100, || {
        for i in 0..1_000 {
            crate::logging::trace!("layout: tab {i} at {:?}, shown=true", (0, 80, 1600, 900));
        }
    });
    let size: u64 = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().metadata().unwrap().len()).sum();
    println!("log files: {} KB", size >> 10);
}

#[cfg(windows)]
#[test]
#[ignore]
fn favicons() {
    use crate::favicon::{self, FaviconCache};
    let url = |i: usize| format!("https://host{i}.example.com/");
    for size in [32u32, 256] {
        let dir = dir(&format!("fav{size}"));
        let bytes = icon_png(size, 0);
        let (before, _) = memory();
        let cache = FaviconCache::new(dir.clone());
        perf(&format!("favicon: store {size} px"), &format!("{} bytes", bytes.len()), 200, || ());
        for i in 0..3_000 {
            cache.store(&url(i), &bytes);
        }
        drop(cache);
        let cache = FaviconCache::new(dir.clone());
        perf(&format!("favicon: first look at 3,000 hosts, {size} px (startup)"), "from disk", 1, || {
            (0..3_000).filter(|&i| cache.get(&url(i)).is_some()).count()
        });
        println!("favicon cache {size} px: +{} MB private", memory().0 - before);
        perf(&format!("favicon: 3,000 more looks, {size} px"), "cached", 5, || (0..3_000).filter(|&i| cache.get(&url(i)).is_some()).count());
        perf(&format!("favicon: 3,000 menu icons from {size} px"), "28 px", 1, || {
            (0..3_000).filter_map(|i| cache.get(&url(i)).and_then(|img| favicon::menu_icon(&img, 28))).count()
        });
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(windows)]
#[test]
#[ignore]
fn process_memory() {
    perf("tick: memory of the process tree", "every process on the machine", 50, crate::memory::browser_usage);
}
