fn main() {
    let dec = app_lib::diag::current_dec_dir().to_string_lossy().to_string();
    let groups = app_lib::db::list_sessions(std::path::Path::new(&dec)).unwrap();
    for g in groups.iter().take(200) {
        if let Ok(msgs) = app_lib::db::dump_group(std::path::Path::new(&dec), &g.id) {
            for m in msgs {
                if m.raw_type == 34359738417 || (m.raw_type & 0xFFFF_FFFF) == 50 {
                    if let Ok(raw) = app_lib::db::dump_msg_raw(std::path::Path::new(&dec), &g.id, m.local_id) {
                        println!("=== type={} (0x{:x}) session={}", raw.local_type, raw.local_type, g.name);
                        println!("{}", raw.raw_text.chars().take(1200).collect::<String>());
                        println!();
                    }
                }
            }
        }
    }
}
