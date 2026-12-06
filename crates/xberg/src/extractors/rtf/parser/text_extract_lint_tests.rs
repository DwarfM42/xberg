use super::extract_text_from_rtf;

#[test]
fn should_restore_formats_at_normalized_unicode_byte_offsets() {
    let (text, tables, images, metadata, formatting) = extract_text_from_rtf(r"{\rtf1 \b A{\i \u233?}B\b0}", true);
    assert_eq!(text, "Aé B");
    assert_eq!((tables.len(), images.len(), metadata.len()), (0, 0, 1));
    assert_eq!(
        formatting
            .spans
            .iter()
            .map(|span| (span.start, span.end, span.bold, span.italic))
            .collect::<Vec<_>>(),
        vec![(0, 1, true, false), (1, 3, true, true), (3, 5, true, false)]
    );
}

#[test]
fn should_restore_hidden_and_unicode_fallback_scopes() {
    let (text, tables, images, metadata, formatting) =
        extract_text_from_rtf(r"{\rtf1\uc1 A{\v Hidden}{\uc2\u1040??}B}", true);
    assert_eq!(text, "AА B");
    assert_eq!(
        (tables.len(), images.len(), metadata.len(), formatting.spans.len()),
        (0, 0, 1, 0)
    );
}

#[test]
fn should_append_footnotes_text_boxes_and_labeled_comments_in_order() {
    for plain in [false, true] {
        let (text, tables, images, metadata, formatting) = extract_text_from_rtf(
            r"{\rtf1 A{\footnote Note}{\shptxt Box}{\annotation{\*\atnid7}Comment}}",
            plain,
        );
        assert_eq!(text, "A\n\n[^1]: Note\n\nBox\n\n[Comment 7]: Comment\n\n");
        assert_eq!(
            (tables.len(), images.len(), metadata.len(), formatting.hyperlinks.len()),
            (0, 0, 1, 0)
        );
    }
}

#[test]
fn should_remap_hyperlink_and_format_spans_after_whitespace_normalization() {
    let (text, _, _, _, formatting) = extract_text_from_rtf(
        r#"{\rtf1 A {\field{\*\fldinst HYPERLINK "https://example.test"}{\fldrslt \b \u233?}} Z}"#,
        true,
    );
    assert_eq!(text, "A é Z");
    assert_eq!(formatting.hyperlinks, vec![(2, 4, "https://example.test".into())]);
    assert_eq!(
        formatting
            .spans
            .iter()
            .map(|span| (span.start, span.end, span.bold))
            .collect::<Vec<_>>(),
        vec![(0, 2, false), (2, 4, true)]
    );
}

#[test]
fn should_preserve_table_cells_placeholders_and_paragraph_metadata_in_both_modes() {
    for (plain, expected_table) in [(true, "A\tB\n"), (false, "| A | B |\n| --- | --- |\n")] {
        let (text, tables, images, metadata, _) =
            extract_text_from_rtf(r"{\rtf1 Before\par\trowd\intbl A\cell B\cell\row After}", plain);
        assert_eq!(text, "Before\n\n[TABLE_ROW]\n\nAfter");
        assert_eq!((tables.len(), images.len()), (1, 0));
        assert_eq!(tables[0].cells, vec![vec!["A", "B"]]);
        assert_eq!(tables[0].markdown, expected_table);
        assert_eq!(
            metadata
                .iter()
                .map(|paragraph| (
                    paragraph.heading_level,
                    paragraph.list_level,
                    paragraph.list_id,
                    paragraph.is_table,
                    paragraph.ordered
                ))
                .collect::<Vec<_>>(),
            vec![
                (0, None, None, false, false),
                (0, None, None, true, false),
                (0, None, None, false, false)
            ]
        );
    }
}

#[test]
fn should_preserve_primary_image_bytes_and_suppress_paired_fallback_in_both_modes() {
    for (plain, expected_text) in [(true, ""), (false, "![image](image.png)")] {
        let (text, tables, images, _, _) = extract_text_from_rtf(
            concat!(
                r"{\rtf1{\*\shppict{\pict\pngblip 89504e47}}",
                r"{\nonshppict{\pict\jpegblip ffd8ffe0}}}"
            ),
            plain,
        );
        assert_eq!(text, expected_text);
        assert_eq!(tables.len(), 0);
        assert_eq!(
            images
                .iter()
                .map(|image| (image.format, image.data.as_slice()))
                .collect::<Vec<_>>(),
            vec![("png", b"\x89PNG".as_slice())]
        );
    }
}

/// Inputs whose group scopes stress inheritance, restore and recovery; the digests were fixed on
/// the full per-group stack implementation, so the sparse records must reproduce them exactly.
fn scope_cases() -> Vec<String> {
    let deep = format!("{{\\rtf1 {}A{} B}}", "{".repeat(300), "}".repeat(300));
    let changed = format!("{{\\rtf1 {}x{}y}}", "{\\b ".repeat(40), "}".repeat(40));
    let mut cases = vec![deep, changed];
    cases.extend(
        [
            r"{\rtf1\ansi\ansicpg1251{\fonttbl{\f0\fcharset0 Arial;}{\f1\fcharset204 Cyr;}}\f0 a{\f1\'e0{\b\'e1}\'e2}\'e0{\ansicpg1252\'e0}\'e0}",
            r"{\rtf1 {\b A{\i B}{\i0\b0 C}D\b0 E\b F}G}",
            r"{\rtf1 {\b x\b0\b y}z}",
            r"{\rtf1 {\uc2 {\u1040??a}\u1041??b}\u1042?c}",
            r"{\rtf1 A{\v H{\v0 V}I}J{\plain K}L}",
            r"{\rtf1 {\*\shppict{\pict\pngblip 89504e47}}{\nonshppict{\pict\wmetafile8 0102}}T{{\*\shppict{\pict\pngblip 89}}}U}",
            r#"{\rtf1 {\field{\*\fldinst HYPERLINK "https://e.x/\'fc"}{\fldrslt {\b \u252?n\u239?}}} after}"#,
            r"{\rtf1 {\header {\b Head}}{\footer Foot}Body}",
            r"{\rtf1 {\b a}}}} b{\i c}}",
            r"}}{\rtf1 x{\b y}}",
            r"{\rtf1 {\cf2 r{\cf2 s}\cf0 t}{\ul u\ulnone v}{\strike w}}",
        ]
        .map(str::to_string),
    );
    cases
}

fn scope_digest(rtf: &str) -> String {
    let spans = |formatting: &super::RtfFormattingData| {
        formatting
            .spans
            .iter()
            .map(|s| (s.start, s.end, s.bold, s.italic, s.underline, s.strikethrough, s.color_index))
            .collect::<Vec<_>>()
    };
    let mut digest = String::new();
    for plain in [true, false] {
        let (text, tables, images, metas, formatting) = extract_text_from_rtf(rtf, plain);
        digest.push_str(&format!(
            "{text:?}|{:?}|{}|{}|{metas:?}|{:?};",
            spans(&formatting),
            tables.len(),
            images.iter().map(|i| (i.format, i.data.len())).collect::<Vec<_>>().len(),
            formatting.hyperlinks
        ));
    }
    let legacy = crate::extractors::rtf::extract_rtf_formatting(rtf);
    digest.push_str(&format!(
        "{:?}|{:?}|{:?}|{:?}",
        spans(&legacy),
        legacy.header_text,
        legacy.footer_text,
        legacy.hyperlinks
    ));
    digest
}

#[test]
fn group_scopes_keep_text_formatting_and_header_footer() {
    const PARAGRAPH: &str =
        "[ParagraphMeta { heading_level: 0, list_level: None, list_id: None, is_table: false, ordered: false }]";
    let expected: Vec<String> = [
        r#""A B"|[]|0|0|P|[];"A B"|[]|0|0|P|[];[]|None|None|[]"#,
        r#""x y"|[(0, 1, true, false, false, false, 0)]|0|0|P|[];"x y"|[(0, 1, true, false, false, false, 0)]|0|0|P|[];[(0, 1, true, false, false, false, 0)]|None|None|[]"#,
        r#""aаб в àà à"|[(0, 3, false, false, false, false, 0), (3, 5, true, false, false, false, 0)]|0|0|P|[];"aаб в àà à"|[(0, 3, false, false, false, false, 0), (3, 5, true, false, false, false, 0)]|0|0|P|[];[(0, 3, false, false, false, false, 0), (3, 5, true, false, false, false, 0)]|None|None|[]"#,
        r#""ABC DEF G"|[(0, 1, true, false, false, false, 0), (1, 2, true, true, false, false, 0), (2, 3, false, false, false, false, 0), (3, 5, true, false, false, false, 0), (5, 6, false, false, false, false, 0), (6, 7, true, false, false, false, 0)]|0|0|P|[];"ABC DEF G"|[(0, 1, true, false, false, false, 0), (1, 2, true, true, false, false, 0), (2, 3, false, false, false, false, 0), (3, 5, true, false, false, false, 0), (5, 6, false, false, false, false, 0), (6, 7, true, false, false, false, 0)]|0|0|P|[];[(0, 1, true, false, false, false, 0), (1, 2, true, true, false, false, 0), (2, 3, false, false, false, false, 0), (3, 5, true, false, false, false, 0), (5, 6, false, false, false, false, 0), (6, 7, true, false, false, false, 0)]|None|None|[]"#,
        r#""xy z"|[(0, 1, true, false, false, false, 0), (1, 2, true, false, false, false, 0)]|0|0|P|[];"xy z"|[(0, 1, true, false, false, false, 0), (1, 2, true, false, false, false, 0)]|0|0|P|[];[(0, 1, true, false, false, false, 0), (1, 2, true, false, false, false, 0)]|None|None|[]"#,
        r#""Аa Бb Вc"|[]|0|0|P|[];"Аa Бb Вc"|[]|0|0|P|[];[]|None|None|[]"#,
        r#""AV JK L"|[]|0|0|P|[];"AV JK L"|[]|0|0|P|[];[]|None|None|[]"#,
        r#""TU"|[]|0|2|P|[];"![image](image.png) T![image](image.png) U"|[]|0|2|P|[];[]|None|None|[]"#,
        r#""ünï after"|[(0, 5, true, false, false, false, 0)]|0|0|P|[(0, 5, "https://e.x/")];"ünï after"|[(0, 5, true, false, false, false, 0)]|0|0|P|[(0, 5, "https://e.x/")];[(0, 5, true, false, false, false, 0)]|None|None|[(0, 5, "https://e.x/")]"#,
        r#""HeadFoot Body"|[(0, 4, true, false, false, false, 0)]|0|0|P|[];"HeadFoot Body"|[(0, 4, true, false, false, false, 0)]|0|0|P|[];[(0, 4, true, false, false, false, 0)]|Some("Head")|Some("Foot")|[]"#,
        r#""a bc"|[(0, 1, true, false, false, false, 0), (1, 3, false, false, false, false, 0), (3, 4, false, true, false, false, 0)]|0|0|P|[];"a bc"|[(0, 1, true, false, false, false, 0), (1, 3, false, false, false, false, 0), (3, 4, false, true, false, false, 0)]|0|0|P|[];[(0, 1, true, false, false, false, 0), (1, 4, false, false, false, false, 0), (4, 5, false, true, false, false, 0)]|None|None|[]"#,
        r#""xy"|[(0, 1, false, false, false, false, 0), (1, 2, true, false, false, false, 0)]|0|0|P|[];"xy"|[(0, 1, false, false, false, false, 0), (1, 2, true, false, false, false, 0)]|0|0|P|[];[(0, 1, false, false, false, false, 0), (1, 2, true, false, false, false, 0)]|None|None|[]"#,
        r#""rs tuvw"|[(0, 2, false, false, false, false, 2), (2, 4, false, false, false, false, 0), (4, 5, false, false, true, false, 0), (5, 6, false, false, false, false, 0), (6, 7, false, false, false, true, 0)]|0|0|P|[];"rs tuvw"|[(0, 2, false, false, false, false, 2), (2, 4, false, false, false, false, 0), (4, 5, false, false, true, false, 0), (5, 6, false, false, false, false, 0), (6, 7, false, false, false, true, 0)]|0|0|P|[];[(0, 2, false, false, false, false, 2), (2, 4, false, false, false, false, 0), (4, 5, false, false, true, false, 0), (5, 6, false, false, false, false, 0), (6, 7, false, false, false, true, 0)]|None|None|[]"#,
    ]
    .iter()
    .map(|digest| digest.replace("|P|", &format!("|{PARAGRAPH}|")))
    .collect();
    let actual: Vec<String> = scope_cases().iter().map(|case| scope_digest(case)).collect();
    assert_eq!(actual, expected, "\n{}", actual.join("\n"));
}
