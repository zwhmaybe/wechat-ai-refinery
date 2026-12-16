fn main() {
    let db = app_lib::diag::current_db_storage();
    for name in [
        "001 分析表格（xx企业202610月业务数据）.xlsx",
        "01 王美丽晋升述职报告 文字版 分享版.pdf",
        "职场AI互动：六种提示词方式（含正反案例）.docx",
        "index.html",
        "不存在的文件.pdf",
    ] {
        match app_lib::media::find_file_by_name(std::path::Path::new(&db), name) {
            Some(p) => {
                let meta = std::fs::metadata(&p).unwrap();
                let text = app_lib::media::preview_text_file(&p).map(|t| format!("text {}B", t.len())).unwrap_or_else(|| "binary".into());
                println!("OK {name} -> {} ({}B, {text})", p.file_name().unwrap().to_string_lossy(), meta.len());
            }
            None => println!("MISS {name}"),
        }
    }
}
