//! 临时验证：zip 正文提取
fn main() {
    let Some(p) = std::env::args().nth(1) else {
        eprintln!("usage: zip_test <file.zip>");
        return;
    };
    match app_lib::media::preview_zip_file(std::path::Path::new(&p)) {
        Some(t) => {
            println!("OK {} chars", t.chars().count());
            println!("----- head -----");
            println!("{}", t.chars().take(1200).collect::<String>());
        }
        None => println!("NONE"),
    }
}
