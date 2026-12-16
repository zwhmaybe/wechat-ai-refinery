// 打印附件解析出来的正文（核对 AI 抽取是否准确）
fn main() {
    let p = std::env::args().nth(1).expect("path");
    let text = app_lib::media::preview_any_file(std::path::Path::new(&p))
        .unwrap_or_else(|| "（解析失败或空）".into());
    println!("== {p}\n{text}");
}
