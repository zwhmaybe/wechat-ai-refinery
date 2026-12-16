use std::path::Path;
fn main() {
    let db = app_lib::diag::current_db_storage();
    let dec = app_lib::diag::current_dec_dir().to_string_lossy().to_string();
    let names = [
        "2026年运营改善活动复盘.xlsx",
        "001 分析表格（xx企业202610月业务数据）.xlsx",
        "职场AI互动：六种提示词方式（含正反案例）.docx",
        "系统基础数据推进计划.pptx",
    ];
    for n in names {
        match app_lib::media::find_file_by_name(Path::new(&db), n) {
            Some(p) => match app_lib::media::preview_office_file(&p) {
                Some(t) => {
                    println!("=== {n} === OK {} chars", t.chars().count());
                    for line in t.lines().take(6) {
                        println!("  {}", line.chars().take(120).collect::<String>());
                    }
                }
                None => println!("=== {n} === 提取失败"),
            },
            None => println!("=== {n} === 文件未找到"),
        }
        let _ = dec;
    }
}
