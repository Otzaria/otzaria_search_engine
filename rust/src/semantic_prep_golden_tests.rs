//! Golden digests of book preparation and of the semantic (recipe-v4) line projection,
//! recorded before the copy-reduction work of issue #106 (22): both must stay byte-identical.

use crate::api::search_engine::{SearchEngine, TextBookMeta, TextStorage};
use crate::indexing_buffers::{OrdinalBuffer, PreparationPolicy, TextBuffer};
use crate::note_spans::{BookNotes, LineNotes};
use otzaria_semantic_search::semantic::chunk_key::{ChunkKey, LineRef};
use otzaria_semantic_search::semantic::chunker::{Chunker, ChunkerConfig};

thread_local! {
    /// Calls of `prepare_text_book_fast` on this thread.
    pub(crate) static FAST_PREPARATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Clone, Copy)]
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
    fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
        // Length-delimited, so ["ab", "c"] and ["a", "bc"] differ.
        for &byte in &(bytes.len() as u64).to_le_bytes() {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    fn u64(&mut self, value: u64) {
        self.feed(&value.to_le_bytes());
    }
}

const NOTE: &str = "<i class=\"footnote\">";

pub(crate) fn fixture_books() -> Vec<(&'static str, String)> {
    let whitespace = [
        "\u{FEFF}<h1>ניקוד ו־BOM</h1>",
        "<h2>פרק א</h2>",
        "וַיֹּ֥אמֶר אֱלֹהִ֖ים יְהִ֣י א֑וֹר&nbsp;וַֽיְהִי־אֽוֹר׃",
        "  רווחים\tטאב\u{00A0}נבסף\u{2028}מפריד\u{3000}רחב  כפול  ",
        "לה\u{FEFF}תיר \u{FEFF} בסימן\u{FEFF}",
        "\u{FEFF}שורה שמתחילה בסימן",
        "",
        "קצר data:abc נשאר",
        "שורה עם <b>הדגשה</b> &amp; סימנים (הוצא) [היצא] {פ}",
        "סיום חלונות\r",
        "\u{200B}\u{200D}\u{180E} רווחי־אפס אינם רווח",
    ]
    .join("\n");
    let notes = [
        "<h1>הערות</h1>".to_string(),
        format!(
            "גוף<sup class=\"footnote-marker\">א</sup>{NOTE}ראשונה זרזיר</i> המשך\
             <sup class=\"footnote-marker\">ב</sup>{NOTE}שנייה  חרטום\u{00A0}</i> סוף\
             {NOTE}נספחת קורקבן</i>"
        ),
        "תורה<sup>רלז</sup> ודרך ארץ קדמה לתורה והלכה למעשה".to_string(),
        "מְ<sup>נַ</sup>שֶּׁה מלך יהודה ומסורת התורה".to_string(),
        "עיקר הדברים<i class='footnote'>ביאור חיצוני<sup>(ב)</sup><i class='footnote'>ביאור \
         פנימי עצמאי על הסוגיה</i> המשך הביאור החיצוני</i> סוף הטקסט העיקרי"
            .to_string(),
        // A note opened in one line and closed two lines later.
        format!("פתיחה {NOTE}הערה שנפתחת כאן"),
        "וממשיכה\u{3000}בשורה שנייה<sup>12</sup>".to_string(),
        "ונסגרת בשלישית</i> והגוף חוזר".to_string(),
        "ראש🙂 <i class='footnote'>חיצון לפני <i class='footnote'>פנימי ראשון".to_string(),
        "פנימי שני<sup>12</sup> זנב פנימי</i> חיצון אחרי</i> סוף".to_string(),
        format!("{NOTE}   </i>הערה ריקה ואחריה גוף"),
        format!("תמונה <img src=\"data:image/png;base64,AAAA\"> אחרי<sup class=\"footnote-marker\">ג</sup>{NOTE}בתמונה ינשוף</i>"),
        "שורה בלי הערה".to_string(),
    ]
    .join("\n");
    let mut long = Vec::new();
    for ordinal in 0..400 {
        long.push(match ordinal % 97 {
            0 => format!("<h2>פרק {ordinal}</h2>"),
            1 | 2 => "קצר".to_string(),
            3 => "הלכה למעשה ".repeat(240),
            4 => format!(
                "ארוכה {NOTE}{}</i> {}",
                "הערה ארוכה ".repeat(60),
                "גוף ".repeat(80)
            ),
            5 => "טקסט מנוקד וַיֹּאמֶר אֱלֹהִים וכל מילה שומרת על ניקודה".to_string(),
            _ => format!("שורה {ordinal} מלאה מילים כדי להיבדק בפני עצמה"),
        });
    }
    long.push(String::new());
    vec![
        ("whitespace", whitespace),
        ("notes", notes),
        ("long", long.join("\n")),
    ]
}

fn policy(engine: &SearchEngine, streaming: bool) -> PreparationPolicy {
    let base = engine.library_preparation_policy();
    if streaming {
        // Small windows: notes and semantic context cross window boundaries.
        PreparationPolicy {
            allow_full_book: false,
            window_lines: 5,
            ..base
        }
    } else {
        PreparationPolicy {
            allow_full_book: true,
            text_bytes: usize::MAX,
            ..base
        }
    }
}

/// `(book/storage/path, digest of every document and fingerprint, digest of the chunk keys)`.
pub(crate) fn preparation_digests(engine: &SearchEngine) -> Vec<(String, u64, u64)> {
    let schema = engine.searcher_for_tests().schema().clone();
    let chunk_key = schema.get_field("chunkKey").unwrap();
    let mut out = Vec::new();
    for (name, text) in fixture_books() {
        let lines = text.split('\n').count() as u32;
        let some: Vec<u32> = (0..lines).filter(|line| line % 3 == 1).collect();
        for (storage_name, storage, stored) in [
            ("text", TextStorage::InIndex, Vec::new()),
            ("library", TextStorage::LibraryDb, Vec::new()),
            ("library-stored", TextStorage::LibraryDb, some),
        ] {
            for streaming in [false, true] {
                let meta = TextBookMeta {
                    title: format!("כותרת {name}"),
                    topics: format!("/בדיקה/{name}"),
                    file_path: format!("{name}.txt"),
                    extra_facets: vec!["/era/1".to_string()],
                    source_hash: 17,
                };
                // In memory, the fast path reads the text whole; spilled, it streams.
                let mut buffer = TextBuffer::new(if streaming { 16 } else { usize::MAX });
                buffer.push_str(&text).unwrap();
                let mut ordinals = OrdinalBuffer::default();
                for &ordinal in &stored {
                    ordinals.push(ordinal).unwrap();
                }
                FAST_PREPARATIONS.with(|runs| runs.set(0));
                let mut prepared = engine
                    .prepare_text_book_buffer(
                        &meta,
                        &mut buffer,
                        storage,
                        &mut ordinals,
                        policy(engine, streaming),
                        &|| false,
                    )
                    .unwrap();
                assert_eq!(
                    FAST_PREPARATIONS.with(|runs| runs.replace(0)),
                    usize::from(!streaming),
                    "{name}: the fast path runs exactly when asked"
                );
                let mut documents = Fnv::new();
                let mut keys = Fnv::new();
                let mut count = 0u64;
                let mut live_keys = 0;
                prepared
                    .for_each_document(|document| {
                        use tantivy::schema::Value;
                        documents.feed(tantivy::Document::to_json(&document, &schema).as_bytes());
                        let key = document
                            .get_first(chunk_key)
                            .and_then(|value| value.as_u64())
                            .unwrap_or(0);
                        live_keys += usize::from(key != 0);
                        keys.u64(key);
                        count += 1;
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(count, u64::from(lines), "{name}");
                assert!(live_keys > 0, "{name}: the chunkKey column is written");
                for value in [
                    count,
                    prepared.content_hash,
                    prepared.text_hash,
                    prepared.metadata_hash,
                    prepared.source_hash,
                ] {
                    documents.u64(value);
                }
                let path = if streaming { "streaming" } else { "fast" };
                out.push((format!("{name}/{storage_name}/{path}"), documents.0, keys.0));
            }
        }
    }
    out
}

/// The recipe-v4 projection of each line, as the indexing passes compute it: from the book's
/// note ranges, with no notes, and from the line's own HTML.
pub(crate) fn semantic_digests() -> Vec<(String, u64)> {
    let directory = tempfile::TempDir::new().unwrap();
    let chunker = Chunker::new(crate::semantic_keys::next_production_chunking()).unwrap();
    let mut out = Vec::new();
    for (name, text) in fixture_books() {
        let raw: Vec<&str> = text.split('\n').collect();
        let sections = crate::semantic_source::sections(&raw);
        let mut notes = BookNotes::new(directory.path());
        notes.push_text(&text).unwrap();
        let mut reader = notes.reader().unwrap();
        let mut offset = 0;
        let mut book = Vec::new();
        let mut empty = Vec::new();
        let mut html = Vec::new();
        for line in &raw {
            let (plain, _) = crate::hebrew_query::normalize_line_for_indexing(line);
            let ranges = reader.line(offset, line.len()).unwrap();
            offset += line.len() + 1;
            book.push(ranges.normalize(line, &plain, None).semantic_parts(&plain));
            empty.push(
                LineNotes::default()
                    .normalize(line, &plain, None)
                    .semantic_parts(&plain),
            );
            html.push(
                crate::note_spans::NoteSpans::from_html(line, &plain, None).semantic_parts(&plain),
            );
        }
        for (kind, parts) in [("book", book), ("none", empty), ("html", html)] {
            let refs: Vec<LineRef<'_>> = parts
                .iter()
                .zip(&sections)
                .map(|((main, _), &section)| LineRef {
                    text: main,
                    section,
                })
                .collect();
            let mut digest = Fnv::new();
            for (index, (main, notes)) in parts.iter().enumerate() {
                digest.feed(main.as_bytes());
                digest.u64(notes.len() as u64);
                for note in notes {
                    digest.feed(note.as_bytes());
                }
                for window in chunker.embedded_windows_with_notes(&refs, index, notes) {
                    digest.feed(ChunkKey::of(&window.text).to_string().as_bytes());
                }
            }
            out.push((format!("{name}/{kind}"), digest.0));
        }
    }
    out
}

fn engine_digests(chunking: Option<ChunkerConfig>) -> Vec<(String, u64, u64)> {
    let directory = tempfile::TempDir::new().unwrap();
    let mut engine = SearchEngine::new(directory.path().to_str().unwrap());
    engine.open_index_writer().unwrap();
    match chunking {
        Some(chunking) => {
            crate::semantic_keys::with_index_chunking(chunking, || preparation_digests(&engine))
        }
        None => preparation_digests(&engine),
    }
}

fn assert_digests(actual: &[(String, u64, u64)], expected: &[(&str, u64, u64)]) {
    let printed: Vec<String> = actual
        .iter()
        .map(|(name, documents, keys)| format!("(\"{name}\", 0x{documents:016x}, 0x{keys:016x}),"))
        .collect();
    assert_eq!(
        actual
            .iter()
            .map(|(name, documents, keys)| (name.as_str(), *documents, *keys))
            .collect::<Vec<_>>(),
        expected,
        "\n{}",
        printed.join("\n")
    );
}

#[test]
fn preparation_is_byte_identical_to_the_recorded_golden() {
    let actual = engine_digests(None);
    for pair in actual.chunks(2) {
        assert_eq!(
            (pair[0].1, pair[0].2),
            (pair[1].1, pair[1].2),
            "{}",
            pair[1].0
        );
    }
    assert_digests(
        &actual,
        &[
            (
                "whitespace/text/fast",
                0xac7345997b09b829,
                0x15110e0207b67363,
            ),
            (
                "whitespace/text/streaming",
                0xac7345997b09b829,
                0x15110e0207b67363,
            ),
            (
                "whitespace/library/fast",
                0x691f243b2c531505,
                0x15110e0207b67363,
            ),
            (
                "whitespace/library/streaming",
                0x691f243b2c531505,
                0x15110e0207b67363,
            ),
            (
                "whitespace/library-stored/fast",
                0x8900bc69cc56395c,
                0x15110e0207b67363,
            ),
            (
                "whitespace/library-stored/streaming",
                0x8900bc69cc56395c,
                0x15110e0207b67363,
            ),
            ("notes/text/fast", 0xe256601826934553, 0xb55a853226d0515d),
            (
                "notes/text/streaming",
                0xe256601826934553,
                0xb55a853226d0515d,
            ),
            ("notes/library/fast", 0x5f9ca6ab34c0e694, 0xb55a853226d0515d),
            (
                "notes/library/streaming",
                0x5f9ca6ab34c0e694,
                0xb55a853226d0515d,
            ),
            (
                "notes/library-stored/fast",
                0xf9a949e4b055f312,
                0xb55a853226d0515d,
            ),
            (
                "notes/library-stored/streaming",
                0xf9a949e4b055f312,
                0xb55a853226d0515d,
            ),
            ("long/text/fast", 0xf3394a8826cdd08d, 0x475d171283f21c52),
            (
                "long/text/streaming",
                0xf3394a8826cdd08d,
                0x475d171283f21c52,
            ),
            ("long/library/fast", 0x449bcb460fb435c7, 0x475d171283f21c52),
            (
                "long/library/streaming",
                0x449bcb460fb435c7,
                0x475d171283f21c52,
            ),
            (
                "long/library-stored/fast",
                0xe2ccf8425dedd943,
                0x475d171283f21c52,
            ),
            (
                "long/library-stored/streaming",
                0xe2ccf8425dedd943,
                0x475d171283f21c52,
            ),
        ],
    );
}

/// The recipe-4 projection the prepare paths compute, which production (recipe 2) never runs.
#[test]
fn recipe_4_preparation_is_byte_identical_to_the_recorded_golden() {
    let actual = engine_digests(Some(crate::semantic_keys::next_production_chunking()));
    // Known gap kept as it is: the fast path reads the book's notes even where streaming does
    // not (`SearchEngine::semantic_notes`), so their LibraryDb keys differ. Memory pressure can
    // move a book from fast to streaming, so close this before production runs recipe 4.
    assert_digests(
        &actual,
        &[
            (
                "whitespace/text/fast",
                0x8222d3f3da4da1f4,
                0xc9d265a01221e993,
            ),
            (
                "whitespace/text/streaming",
                0x8222d3f3da4da1f4,
                0xc9d265a01221e993,
            ),
            (
                "whitespace/library/fast",
                0x4e0f96877b9aeafe,
                0xc9d265a01221e993,
            ),
            (
                "whitespace/library/streaming",
                0x4e0f96877b9aeafe,
                0xc9d265a01221e993,
            ),
            (
                "whitespace/library-stored/fast",
                0x4889f22a1e67ea2f,
                0xc9d265a01221e993,
            ),
            (
                "whitespace/library-stored/streaming",
                0x4889f22a1e67ea2f,
                0xc9d265a01221e993,
            ),
            ("notes/text/fast", 0xf5c69524350e2a17, 0x7d9783b846845003),
            (
                "notes/text/streaming",
                0xf5c69524350e2a17,
                0x7d9783b846845003,
            ),
            ("notes/library/fast", 0x11dd4af87399e5b4, 0x7d9783b846845003),
            (
                "notes/library/streaming",
                0x3d1bfe1ed949647e,
                0x0402c1cf28337d28,
            ),
            (
                "notes/library-stored/fast",
                0xfc7f2237b5738d26,
                0x7d9783b846845003,
            ),
            (
                "notes/library-stored/streaming",
                0xfc7f2237b5738d26,
                0x7d9783b846845003,
            ),
            ("long/text/fast", 0x4328f2c0f84216ac, 0x64e3d9c77d6856fa),
            (
                "long/text/streaming",
                0x4328f2c0f84216ac,
                0x64e3d9c77d6856fa,
            ),
            ("long/library/fast", 0xd87b227ad019af1c, 0x64e3d9c77d6856fa),
            (
                "long/library/streaming",
                0xd87b227ad019af1c,
                0x64e3d9c77d6856fa,
            ),
            (
                "long/library-stored/fast",
                0x938087c1b1f6567a,
                0x64e3d9c77d6856fa,
            ),
            (
                "long/library-stored/streaming",
                0x938087c1b1f6567a,
                0x64e3d9c77d6856fa,
            ),
        ],
    );
}

#[test]
fn semantic_projection_is_byte_identical_to_the_recorded_golden() {
    let actual = semantic_digests();
    let printed: Vec<String> = actual
        .iter()
        .map(|(name, digest)| format!("(\"{name}\", 0x{digest:016x}),"))
        .collect();
    let expected: &[(&str, u64)] = &[
        ("whitespace/book", 0x13ad1ed061828ff7),
        ("whitespace/none", 0x13ad1ed061828ff7),
        ("whitespace/html", 0x13ad1ed061828ff7),
        ("notes/book", 0x8c5c8444ce4d5eb1),
        ("notes/none", 0xd9125967fcfaef1b),
        ("notes/html", 0xd9125967fcfaef1b),
        ("long/book", 0x9d4633bb9b9b8d5e),
        ("long/none", 0x9d4633bb9b9b8d5e),
        ("long/html", 0x9d4633bb9b9b8d5e),
    ];
    assert_eq!(
        actual
            .iter()
            .map(|(name, digest)| (name.as_str(), *digest))
            .collect::<Vec<_>>(),
        expected,
        "\n{}",
        printed.join("\n")
    );
}

fn bench_book() -> String {
    let books = fixture_books();
    let mut lines = Vec::new();
    for round in 0..40 {
        lines.push(format!("<h1>סבב {round}</h1>"));
        for (_, text) in &books {
            lines.extend(text.split('\n').map(str::to_owned));
        }
    }
    lines.join("\n")
}

fn least_micros(runs: usize, mut f: impl FnMut()) -> u128 {
    (0..runs)
        .map(|_| {
            let started = std::time::Instant::now();
            f();
            started.elapsed().as_micros()
        })
        .min()
        .unwrap()
}

/// Whole-book preparation, and the recipe-v4 line projection on this thread.
#[test]
#[ignore = "timing; run alone with --release"]
fn measure_preparation_copies() {
    let text = bench_book();
    let directory = tempfile::TempDir::new().unwrap();
    let mut engine = SearchEngine::new(directory.path().to_str().unwrap());
    engine.open_index_writer().unwrap();
    let meta = TextBookMeta {
        title: "בדיקה".to_string(),
        topics: "/בדיקה".to_string(),
        file_path: "bench.txt".to_string(),
        extra_facets: Vec::new(),
        source_hash: 0,
    };
    for streaming in [false, true] {
        let mut keys = 0;
        let micros = least_micros(7, || {
            let mut buffer = TextBuffer::new(if streaming { 16 } else { usize::MAX });
            buffer.push_str(&text).unwrap();
            let prepared = engine
                .prepare_text_book_buffer(
                    &meta,
                    &mut buffer,
                    TextStorage::InIndex,
                    &mut OrdinalBuffer::default(),
                    PreparationPolicy {
                        window_lines: 512,
                        ..policy(&engine, streaming)
                    },
                    &|| false,
                )
                .unwrap();
            keys = prepared.keys_time.as_micros();
        });
        println!(
            "prepare streaming={streaming} lines={} bytes={} least_us={micros} keys_us={keys}",
            text.split('\n').count(),
            text.len()
        );
    }
    let notes_dir = tempfile::TempDir::new().unwrap();
    let mut notes = BookNotes::new(notes_dir.path());
    notes.push_text(&text).unwrap();
    let mut reader = notes.reader().unwrap();
    let mut offset = 0;
    let lines: Vec<_> = text
        .split('\n')
        .map(|raw| {
            let (plain, vocalized) = crate::hebrew_query::normalize_line_for_indexing(raw);
            let ranges = reader.line(offset, raw.len()).unwrap();
            offset += raw.len() + 1;
            let spans = ranges.normalize(raw, &plain, vocalized.as_deref());
            (raw, plain, ranges, spans)
        })
        .collect();
    // The fast path at bfd9ff9: normalize again, project, then clone the notes for the keys.
    let head = || {
        let mut sink = 0;
        for (raw, plain, ranges, _) in &lines {
            let (main, notes) = ranges.normalize(raw, plain, None).semantic_parts(plain);
            sink += main.len() + notes.clone().len();
        }
        sink
    };
    let (_, crate::allocation_counter::Usage { bytes, calls, .. }) =
        crate::allocation_counter::measure(head);
    let micros = least_micros(7, || {
        std::hint::black_box(head());
    });
    println!(
        "v4 projection (normalize + semantic_parts + clone): lines={} allocs={calls} bytes={bytes} least_us={micros}",
        lines.len()
    );
    // Now: the spans of the parallel pass, projected once, notes borrowed by the keys.
    let reused = || {
        let mut sink = 0;
        for (_, plain, _, spans) in &lines {
            let (main, notes) = spans.semantic_main(plain);
            let borrowed: &[String] = &notes;
            sink += main.map_or(plain.len(), |main| main.len()) + borrowed.len();
        }
        sink
    };
    assert_eq!(head(), reused());
    let (_, crate::allocation_counter::Usage { bytes, calls, .. }) =
        crate::allocation_counter::measure(reused);
    let micros = least_micros(7, || {
        std::hint::black_box(reused());
    });
    println!(
        "v4 projection (reused spans + semantic_main): lines={} allocs={calls} bytes={bytes} least_us={micros}",
        lines.len()
    );
}
