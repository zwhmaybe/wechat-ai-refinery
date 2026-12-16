fn main() {
    let dec = app_lib::diag::current_dec_dir();
    let db_storage = app_lib::diag::current_db_storage();
    let sessions = app_lib::db::list_sessions(&dec).expect("sessions");
    let s = sessions.iter().find(|x| x.name.contains(&app_lib::diag::arg_or("kw", ""))).expect("session");
    let msgs = app_lib::db::dump_group(&dec, &s.id).expect("dump");
    for m in msgs.iter().filter(|m| m.kind == "图片") {
        if let Some((b, _mime)) = app_lib::media::image_bytes_for_msg(std::path::Path::new(&db_storage), &dec, &s.id, m.local_id) {
            std::fs::write(r"D:\Code\wechat-ai-refinery\.tmp\real_img.png", &b).unwrap();
            println!("saved {} bytes", b.len());
        }
    }
}
