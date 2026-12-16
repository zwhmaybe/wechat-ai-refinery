fn main() {
    // 用一张真实聊天图片测 chat_rich 返回
    let dec = app_lib::diag::current_dec_dir();
    let db_storage = app_lib::diag::current_db_storage();
    let sessions = app_lib::db::list_sessions(&dec).expect("list_sessions");
    let s = sessions.iter().find(|s| s.name.contains(&app_lib::diag::arg_or("kw", ""))).expect("session");
    let msgs = app_lib::db::dump_group(&dec, &s.id).expect("dump");
    let mut imgs = Vec::new();
    for m in msgs.iter().filter(|m| m.kind == "图片") {
        if let Some((b, mime)) = app_lib::media::image_bytes_for_msg(std::path::Path::new(&db_storage), &dec, &s.id, m.local_id) {
            println!("img {} bytes mime={}", b.len(), mime);
            imgs.push((b, mime));
        }
    }
    if imgs.is_empty() { println!("no images"); return; }
    let cfg = app_lib::config::load();
    let p = cfg.providers.first().unwrap().clone();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let r = rt.block_on(app_lib::ai::chat_rich(&p, "你是订单识别助手，只输出 JSON。", "这是客户的聊天图片，请用 JSON 输出图中能看清的所有文字：{\"text\":\"...\"}", &imgs, 300));
    match r {
        Ok(s) => println!("OK len={} head={}", s.chars().count(), s.chars().take(800).collect::<String>()),
        Err(e) => println!("ERR: {e}"),
    }
}
