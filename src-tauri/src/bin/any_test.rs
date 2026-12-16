//! 临时验证：通用文件正文提取（zip / pdf / office / 文本）
fn main() {
    let Some(p) = std::env::args().nth(1) else {
        eprintln!("usage: any_test <file>");
        return;
    };
    match app_lib::media::preview_any_file(std::path::Path::new(&p)) {
        Some(t) => {
            println!("OK {} chars", t.chars().count());
            println!("----- head -----");
            println!("{}", t.chars().take(1200).collect::<String>());
        }
        None => println!("NONE"),
    }
}
