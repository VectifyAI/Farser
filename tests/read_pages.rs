//! `read_pages`: per-page runs in paint order, the page frame, style.

use farser::lopdf::{dictionary, Document, Object, Stream};
use farser::{read_pages, PageItems, PageRotation, ReadOptions};

/// One page per content stream, Helvetica as /F1 with known widths, an
/// optional /Rotate and a MediaBox with a non-zero origin. /F2 is the same
/// font with a ToUnicode CMap: its `a` reads "A " and its `s` two spaces.
fn pdf(pages: &[(&str, i64)]) -> Vec<u8> {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font = dictionary! {
        "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica-Bold",
        "FirstChar" => 32, "LastChar" => 126,
        "Widths" => Object::Array((32..=126).map(|_| 500.into()).collect()),
    };
    let font_id = doc.add_object(font.clone());
    let to_unicode = "/CIDInit /ProcSet findresource begin 12 dict begin begincmap \
        /CMapName /T def /CMapType 2 def \
        1 begincodespacerange <00> <FF> endcodespacerange \
        3 beginbfchar <4E> <004E> <61> <00410020> <73> <00200020> endbfchar \
        endcmap CMapName currentdict /CMap defineresource pop end end";
    let to_unicode_id = doc.add_object(Stream::new(dictionary! {}, to_unicode.into()));
    let mut mapped = font;
    mapped.set("ToUnicode", to_unicode_id);
    let mapped_id = doc.add_object(mapped);
    let mut kids = Vec::new();
    for (content, rotate) in pages {
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id,
            "MediaBox" => vec![10.into(), 20.into(), 622.into(), 812.into()],
            "Rotate" => *rotate,
            "Contents" => content_id,
            "Resources" => dictionary! {
                "Font" => dictionary! { "F1" => font_id, "F2" => mapped_id },
            },
        });
        kids.push(page_id.into());
    }
    let count = kids.len() as i64;
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => count }),
    );
    let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog_id);
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

fn texts(page: &PageItems) -> Vec<&str> {
    page.items.iter().map(|it| it.text.as_str()).collect()
}

#[test]
fn runs_come_in_paint_order_in_user_space_unmerged() {
    // The lower line is painted first; a second run continues it.
    let bytes = pdf(&[(
        "BT /F1 10 Tf 100 100 Td (low) Tj ET \
         BT /F1 10 Tf 115 100 Td ( line) Tj ET \
         BT /F1 10 Tf 100 700 Td (high) Tj ET",
        90,
    )]);
    let pages = read_pages(&bytes, ReadOptions::default()).unwrap();
    assert_eq!(pages.len(), 1);
    let page = &pages[0];
    assert_eq!(page.page, 1);
    assert_eq!(page.rotate, 90);
    assert!(page.page_box_declared);
    assert_eq!((page.page_box.x0, page.page_box.y0), (10.0, 20.0));
    assert_eq!(texts(page), ["low", " line", "high"]);
    let low = &page.items[0];
    // Raw user space: not shifted by the MediaBox origin, not turned by /Rotate.
    assert_eq!((low.x, low.y), (100.0, 100.0));
    assert_eq!(low.width, 15.0);
    assert_eq!(low.font, "Helvetica-Bold");
    assert!(low.is_bold);

    let merged = read_pages(
        &bytes,
        ReadOptions {
            merge_lines: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(texts(&merged[0]), ["high", "low line"]);
}

#[test]
fn rotate_is_snapped_to_a_right_angle() {
    let bytes = pdf(&[("", -90), ("", 450), ("", 100), ("", 0)]);
    let pages = read_pages(&bytes, ReadOptions::default()).unwrap();
    let rotates: Vec<u16> = pages.iter().map(|page| page.rotate).collect();
    assert_eq!(rotates, [270, 90, 90, 0]);
}

#[test]
fn painted_width_ends_a_run_at_its_last_glyph() {
    // Two glyphs of 5 pt, then the pen is pulled back 5.62 pt.
    let bytes = pdf(&[("BT /F1 10 Tf 100 100 Td [(IN) 562] TJ ET", 0)]);
    let width = |painted_width| {
        let options = ReadOptions {
            painted_width,
            ..Default::default()
        };
        read_pages(&bytes, options).unwrap()[0].items[0].width
    };
    assert!((width(false) - 4.38).abs() < 0.01, "{}", width(false));
    assert!((width(true) - 10.0).abs() < 0.01, "{}", width(true));
}

#[test]
fn painted_width_leaves_out_the_spaces_at_a_runs_ends() {
    // Every glyph is 5 pt wide and a space carries 30 pt of word spacing.
    let run = |content: &str, painted_width| {
        let bytes = pdf(&[(content, 0)]);
        let options = ReadOptions {
            painted_width,
            ..Default::default()
        };
        let item = &read_pages(&bytes, options).unwrap()[0].items[0];
        (item.x, item.width)
    };
    for (content, advance, painted) in [
        (
            "BT /F1 10 Tf 30 Tw 100 100 Td ( IN ) Tj ET",
            (100.0, 80.0),
            (135.0, 10.0),
        ),
        (
            "BT /F1 10 Tf 100 100 Td 0 0 ( IN ) \" ET",
            (100.0, 20.0),
            (105.0, 10.0),
        ),
        // " A IN " is 120 pt, the pen is pulled back 30 pt, "OUT " is 50 pt.
        (
            "BT /F1 10 Tf 30 Tw 100 100 Td [( A IN ) 3000 (OUT )] TJ ET",
            (100.0, 140.0),
            (135.0, 70.0),
        ),
        (
            "BT /F1 10 Tf 100 100 Td [( ) (IN) ( )] TJ ET",
            (100.0, 20.0),
            (105.0, 10.0),
        ),
        // The run before a column gap ends at its last glyph too.
        (
            "BT /F1 10 Tf 100 100 Td [(IN) 562 -5000 (OUT)] TJ ET",
            (100.0, 4.38),
            (100.0, 10.0),
        ),
        // A code that reads "A " paints its glyph; one that reads two
        // spaces is one glyph's room.
        (
            "BT /F2 10 Tf 100 100 Td (Na) Tj ET",
            (100.0, 10.0),
            (100.0, 10.0),
        ),
        (
            "BT /F2 10 Tf 100 100 Td (sNs) Tj ET",
            (100.0, 15.0),
            (105.0, 5.0),
        ),
        (
            "BT /F2 10 Tf 100 100 Td [(s) (Na) (s)] TJ ET",
            (100.0, 20.0),
            (105.0, 10.0),
        ),
        // The glyphs an ActualText stands for: one string, an array whose
        // pen is pulled back 30 pt, and strings of their own for the spaces.
        (
            "BT /F1 10 Tf 30 Tw 100 100 Td /Span <</ActualText ( IN )>> BDC ( IN ) Tj EMC ET",
            (100.0, 80.0),
            (135.0, 10.0),
        ),
        (
            "BT /F1 10 Tf 30 Tw 100 100 Td /Span <</ActualText (A IN )>> BDC [( A IN ) 3000] TJ EMC ET",
            (100.0, 90.0),
            (135.0, 50.0),
        ),
        (
            "BT /F1 10 Tf 100 100 Td /Span <</ActualText (IN )>> BDC 0 0 ( ) \" (IN) Tj ( ) Tj EMC ET",
            (100.0, 20.0),
            (105.0, 10.0),
        ),
    ] {
        for (got, want) in [
            (run(content, false), advance),
            (run(content, true), painted),
        ] {
            assert!(
                (got.0 - want.0).abs() < 0.01 && (got.1 - want.1).abs() < 0.01,
                "{content}: {got:?}, not {want:?}"
            );
        }
    }
}

#[test]
fn lean_reads_the_same_text() {
    let bytes = std::fs::read("tests/fixtures/font_metadata_faces.pdf").unwrap();
    let full = read_pages(&bytes, ReadOptions::default()).unwrap();
    let lean = read_pages(
        &bytes,
        ReadOptions {
            lean: true,
            ..Default::default()
        },
    )
    .unwrap();
    let text = |pages: &[PageItems]| -> Vec<String> {
        pages
            .iter()
            .flat_map(|p| p.items.iter().map(|it| it.text.clone()))
            .collect()
    };
    assert_eq!(text(&full), text(&lean));
    // The embedded programs say more about weight than the descriptors do.
    let weights = |pages: &[PageItems]| {
        pages
            .iter()
            .flat_map(|p| &p.items)
            .filter(|it| it.font_weight.is_some())
            .count()
    };
    assert!(weights(&full) >= weights(&lean));
}

#[test]
fn a_rotated_page_unturns_back_to_user_space() {
    // Two runs reading bottom-to-top (90°): the extractor turns the frame.
    let bytes = pdf(&[(
        "BT /F1 10 Tf 0 1 -1 0 200 100 Tm (up one) Tj ET \
         BT /F1 10 Tf 0 1 -1 0 220 100 Tm (up two) Tj ET",
        0,
    )]);
    let mut page = read_pages(&bytes, ReadOptions::default())
        .unwrap()
        .remove(0);
    assert_eq!(page.frame_rotation, PageRotation::Ccw);
    assert!(page.items.iter().all(|it| it.rotation == 0.0));
    page.unturn();
    let first = &page.items[0];
    assert_eq!(first.rotation, 90.0);
    // Baseline at x = 200, the glyphs extending left of it, from y = 100 up.
    assert!((first.x + first.width - 200.0).abs() < 0.01, "{first:?}");
    assert!((first.y - 100.0).abs() < 0.01, "{first:?}");
    assert!((first.height - 30.0).abs() < 0.01, "{first:?}");
}
