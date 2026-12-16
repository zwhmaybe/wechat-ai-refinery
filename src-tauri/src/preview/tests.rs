use super::*;
use std::io::Write;
use zip::{write::SimpleFileOptions, ZipWriter};

fn archive(parts: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for &(name, bytes) in parts {
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

#[test]
fn excel_in_zip_preserves_entities_columns_and_relationships() {
    let xlsx = archive(&[
        ("xl/workbook.xml", br#"<workbook><sheets><sheet name="A&amp;B" r:id="rId8"/></sheets></workbook>"#),
        ("xl/_rels/workbook.xml.rels", br#"<Relationships><Relationship Id="rId8" Target="/xl/worksheets/sheet3.xml"/></Relationships>"#),
        ("xl/sharedStrings.xml",br#"<x:sst><x:si><x:r><x:t>&#24037;</x:t></x:r><x:r><x:t>&#x53F7;</x:t></x:r></x:si></x:sst>"#),
        ("xl/worksheets/sheet3.xml",br#"<worksheet><row><c r="A1" t="s"><v>0</v></c><c r="B1"/><c r="D1" t="inlineStr"><is><t>&#8730;&amp;&#9675;</t></is></c><c t="str"><v>&quot;ok&quot;</v></c></row><row><c><f>1+1</f><v>2</v></c><c><f>B1*10</f></c></row></worksheet>"#),
    ]);
    let outer = archive(&[("考勤表.xlsx", &xlsx), ("清单.txt", b"keep &amp; literal")]);
    let text = zip_content(ZipArchive::new(Cursor::new(outer)).unwrap()).unwrap();
    assert!(text.contains("工作表：A&B"));
    assert!(text.contains("工号\t\t\t√&○\t\"ok\"\n2\t=B1*10"));
    assert!(!text.contains(".xml"));
    assert!(text.contains("keep &amp; literal"));
}

#[test]
fn docx_and_pptx_read_text_nodes_only() {
    let word = archive(&[("word/document.xml", br#"<w:p><w:instrText>SKIP</w:instrText><w:r><w:t>&quot;&#x4E2D;&#25991;&quot;</w:t><w:tab/><w:t><![CDATA[&amp;]]></w:t></w:r></w:p>"#)]);
    let slides = archive(&[
        ("ppt/slides/slide10.xml", b"<a:p><a:t>last</a:t></a:p>"),
        ("ppt/slides/slide2.xml", b"<a:p><a:t>A &lt; B</a:t></a:p>"),
    ]);
    let zip = archive(&[("word.docx", &word), ("demo.pptx", &slides)]);
    let text = zip_content(ZipArchive::new(Cursor::new(zip)).unwrap()).unwrap();
    assert!(text.contains("\"中文\"\t&amp;"));
    assert!(!text.contains("SKIP"));
    assert!(text.find("A < B").unwrap() < text.find("last").unwrap());
}

#[test]
fn gb18030_utf16_bom_html_and_binary() {
    let (gb, _, _) = GB18030.encode("研发,姓名");
    assert_eq!(text_content(&gb, "csv", false).unwrap(), "研发,姓名");
    assert_eq!(zip_name(&gb, "broken"), "研发,姓名");
    for enc in [UTF_16BE, UTF_16LE] {
        let bytes: Vec<u8> = "\u{feff}纪要"
            .encode_utf16()
            .flat_map(|v| {
                if enc == UTF_16LE {
                    v.to_le_bytes()
                } else {
                    v.to_be_bytes()
                }
            })
            .collect();
        assert_eq!(text_content(&bytes, "txt", false).unwrap(), "纪要");
    }
    let html = b"<style>SKIP</style><p>A&nbsp;&amp; &#x4e2d;</p><script>SKIP</script>";
    assert_eq!(text_content(html, "html", false).unwrap().trim(), "A & 中");
    assert!(text_content(&[0, 1, 2, 3, 4, 0xff], "bin", false).is_none());
    assert!(text_content("乱码\u{fffd}".as_bytes(), "txt", false).is_none());
}

#[test]
fn truncated_preview_stops_on_character_boundary() {
    let data = "中".repeat(TEXT_LIMIT / 3 + 2);
    let text = read_text(data.as_bytes(), "txt").unwrap();
    assert_eq!(text, "中".repeat(TEXT_LIMIT / 3));
}

#[test]
fn missing_or_invalid_office_parts_do_not_leak_xml() {
    let broken = archive(&[
        ("xl/workbook.xml", b"<bad>"),
        ("xl/worksheets/sheet1.xml", b"<bad>SKIP"),
    ]);
    assert!(zip_content(ZipArchive::new(Cursor::new(broken)).unwrap()).is_none());
}

#[test]
fn video_lookup_uses_session_and_ignores_ambiguous_matches() {
    use crate::media::{local_video, video_cover};
    use std::fs;
    let root = std::env::temp_dir().join(format!(
        "refinery-preview-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let db = root.join("db_storage");
    let videos = root.join("msg/video");
    fs::create_dir_all(&videos).unwrap();
    fs::create_dir_all(root.join("message")).unwrap();
    let con = rusqlite::Connection::open(root.join("message/message_resource.db")).unwrap();
    con.execute_batch("CREATE TABLE ChatName2Id(user_name TEXT);
        INSERT INTO ChatName2Id VALUES('A'),('B');
        CREATE TABLE MessageResourceInfo(chat_id, message_id, message_local_id);
        INSERT INTO MessageResourceInfo VALUES(1,1,20),(2,2,20);
        CREATE TABLE MessageResourceDetail(message_id,size,type);
        INSERT INTO MessageResourceDetail VALUES (1,8,131074),(2,7,131074),(1,4,196610),(2,5,196610);").unwrap();
    drop(con);
    fs::write(videos.join("a.mp4"), [1; 8]).unwrap();
    fs::write(videos.join("b.mp4"), [2; 7]).unwrap();
    fs::write(videos.join("c.jpg"), [0xff, 0xd8, 0xff, 1]).unwrap();
    fs::write(videos.join("d.jpg"), [0xff, 0xd8, 0xff, 2, 3]).unwrap();
    let ctx = Some((root.as_path(), "B", 20));
    assert_eq!(
        local_video(&db, ctx, None, None).unwrap(),
        videos.join("b.mp4")
    );
    assert_eq!(video_cover(&db, &root, "B", 20, None).unwrap().len(), 5);
    assert_eq!(
        local_video(&db, None, None, Some(8)).unwrap(),
        videos.join("a.mp4")
    );
    fs::write(videos.join("duplicate.mp4"), [3; 7]).unwrap();
    assert!(local_video(&db, ctx, None, None).is_none());
    assert_eq!(
        local_video(&db, ctx, Some("b"), None).unwrap(),
        videos.join("b.mp4")
    );
    fs::remove_dir_all(&root).unwrap();
}
