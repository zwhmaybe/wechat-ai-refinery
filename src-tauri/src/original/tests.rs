use super::*;
use std::fs;

#[test]
fn original_html_is_full_and_styled_while_extraction_is_plain() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("长页面.html");
    let html = format!("<!doctype html><html><head><style>h1{{color:red}}</style></head><body>开头<!--{}--><h1>尾部</h1><script>let n=42</script></body></html>", "报价".repeat(60000));
    fs::write(&path, &html).unwrap();
    let original = read_original(&path).unwrap();
    assert!(original.value.contains("<style>h1{color:red}</style>"));
    assert!(original
        .value
        .contains("<h1>尾部</h1><script>let n=42</script>"));
    assert!(original.value.contains("Content-Security-Policy"));
    assert!(!original.incomplete);
    let ai = preview::preview_any_file(&path).unwrap();
    assert!(ai.contains("开头"));
    assert!(!ai.contains("color:red"));
}

#[test]
fn assets_resolve_from_document_and_css_directories() {
    let dir = tempfile::tempdir().unwrap();
    let assets = dir.path().join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(assets.join("a.css"), "body{background:url('../图.png')}").unwrap();
    fs::write(assets.join("app.js"), "let n=42").unwrap();
    fs::write(dir.path().join("图.png"), "sample").unwrap();
    let file = dir.path().join("index.html");
    let html = r#"<link rel="stylesheet" href="assets/a.css?v=1"><img src="%E5%9B%BE.png"><script src="assets/app.js"></script>"#;
    let result = html_document(&file, html).unwrap();
    assert!(!result.incomplete);
    assert!(result
        .value
        .contains("data:text/javascript;charset=utf-8;base64,"));
    assert!(result.value.contains("data:image/png;base64,"));
    let data = result
        .value
        .split("data:text/css;charset=utf-8;base64,")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let css = String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .unwrap(),
    )
    .unwrap();
    assert!(css.contains("data:image/png;base64,"));
    let bad = html_document(&file, "<link rel='stylesheet' href='missing.css'>").unwrap();
    assert!(bad.incomplete);
}

#[test]
fn files_match_by_size_then_time_and_allow_numbered_copies() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("db_storage");
    let folder = root.path().join("msg/file");
    fs::create_dir_all(&folder).unwrap();
    for (name, bytes, time) in [
        ("index.html", 4, 100),
        ("index(1).html", 4, 300),
        ("index (2).html", 5, 800),
        ("index.html.exe", 6, 500),
    ] {
        let path = folder.join(name);
        fs::write(&path, vec![b'x'; bytes]).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(time))
            .unwrap();
    }
    assert_eq!(
        media::find_attachment(&db, "index.html", Some(4), Some(301)).unwrap(),
        folder.join("index(1).html")
    );
    assert_eq!(
        media::find_attachment(&db, "index.html", Some(5), Some(100)).unwrap(),
        folder.join("index (2).html")
    );
    assert!(media::find_attachment(&db, "index.html", Some(6), None).is_none());
    assert!(!can_open(Path::new("index.html.exe")));
    for name in [
        "index.html",
        "合同.pdf",
        "报价.xlsx",
        "演示.pptx",
        "文件.zip",
        "合同.docx",
    ] {
        assert!(can_open(Path::new(name)));
    }
}

#[test]
fn plain_text_round_trips_beyond_ai_limits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("纪要.txt");
    let original = format!("{}\n原样 &amp; 最后一行", "中文".repeat(70000));
    let (bytes, _, _) = encoding_rs::GB18030.encode(&original);
    fs::write(&path, bytes).unwrap();
    assert_eq!(read_original(&path).unwrap().value, original);
}
