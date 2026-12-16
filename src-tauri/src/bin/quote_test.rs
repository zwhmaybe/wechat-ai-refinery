fn main() {
    let dec = app_lib::diag::current_dec_dir().to_string_lossy().to_string();
    let msgs = app_lib::db::dump_group(std::path::Path::new(&dec), "56030522701@chatroom").unwrap();
    let mut n = 0;
    for m in &msgs {
        if m.body.starts_with("[引用]") {
            println!("{} | {} | {}", m.time, m.sender, &m.body[..m.body.len().min(200)]);
            n += 1;
            if n >= 6 { break; }
        }
    }
    println!("total quote msgs = {}", n);
    // 视频
    for m in &msgs {
        if m.kind == "视频" {
            println!("VIDEO: {} | {}", m.time, m.body);
        }
    }
}
