fn main() {
    let dec = app_lib::diag::current_dec_dir().to_string_lossy().to_string();
    for lid in [62i64, 61, 28] {
        match app_lib::db::dump_msg_raw(std::path::Path::new(&dec), "51708072779@chatroom", lid) {
            Ok(r) => {
                println!("--- lid={} type={} 0x{:x} sender={} time={}", r.local_id, r.local_type, r.local_type, r.sender, r.create_time_text);
                println!("    raw_text[..120]: {:?}", &r.raw_text.chars().take(120).collect::<String>());
                println!("    hex[..40]: {}", &r.raw_hex[..40.min(r.raw_hex.len())]);
                println!("    media: {:?}", r.media_files.lines().take(2).collect::<Vec<_>>());
            }
            Err(e) => println!("lid={lid} ERR {e}"),
        }
    }
}
