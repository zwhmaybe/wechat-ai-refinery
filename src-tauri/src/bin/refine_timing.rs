use std::time::Instant;
fn main() {
    let dec = app_lib::diag::current_dec_dir();
    let db_storage = app_lib::diag::current_db_storage();
    let sessions = app_lib::db::list_sessions(&dec).expect("sessions");
    let s = sessions.iter().find(|x| x.name.contains(&app_lib::diag::arg_or("kw", ""))).expect("session");
    let t0 = Instant::now();
    let msgs = app_lib::db::dump_group(&dec, &s.id).expect("dump");
    println!("dump_group: {:?} ({} msgs)", t0.elapsed(), msgs.len());
    let t1 = Instant::now();
    let tl = app_lib::db::render_timeline(&msgs);
    println!("render_timeline: {:?} ({} chars)", t1.elapsed(), tl.chars().count());
    // 附件解析耗时（用公开的 preview_any_file 走一遍）
    let t2 = Instant::now();
    for m in msgs.iter().filter(|m| m.file_name.is_some()) {
        let f = m.file_name.clone().unwrap_or_default();
        let t = Instant::now();
        if let Some(p) = app_lib::media::find_attachment(std::path::Path::new(&db_storage), &f, m.media_length, Some(m.ts)) {
            let t2b = Instant::now();
            let txt = app_lib::media::preview_any_file(&p);
            println!("  附件 {} find={:?} parse={:?} chars={}", f, t2b - t, t2b.elapsed(), txt.map(|x| x.chars().count()).unwrap_or(0));
        } else { println!("  附件 {} not found ({:?})", f, t.elapsed()); }
    }
    println!("attachments total: {:?}", t2.elapsed());
    let t3 = Instant::now();
    let mut n = 0;
    for m in msgs.iter().filter(|m| m.kind == "图片") {
        if app_lib::media::image_bytes_for_msg(std::path::Path::new(&db_storage), &dec, &s.id, m.local_id).is_some() { n += 1; }
    }
    println!("images: {:?} ({} 张)", t3.elapsed(), n);
    let t4 = Instant::now();
    let mut vn = 0;
    for m in msgs.iter().filter(|m| m.kind == "语音") {
        if app_lib::media::find_voice_data(&dec, &s.id, m.local_id).is_some() { vn += 1; }
    }
    println!("voices: {:?} ({} 条)", t4.elapsed(), vn);
}
