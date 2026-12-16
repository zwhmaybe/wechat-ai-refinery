fn main() {
    let dec = app_lib::diag::current_dec_dir();
    let db_storage = app_lib::diag::current_db_storage();
    let sessions = app_lib::db::list_sessions(&dec).expect("sessions");
    let s = sessions.iter().find(|x| x.name.contains(&app_lib::diag::arg_or("kw", ""))).expect("session");
    let msgs = app_lib::db::dump_group(&dec, &s.id).expect("dump");
    let cfg = app_lib::config::load();
    let p = cfg.providers.first().unwrap().clone();
    // 复刻 order 模板（纯文本部分）
    let timeline = app_lib::db::render_timeline(&msgs);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let user = format!("客户会话：{}\n【消息时间线】\n{}\n\n请只输出 JSON：{{\"is_order\":true,\"order\":{{\"customer_name\":\"\",\"items\":[]}}}}", s.name, timeline);
    let r = rt.block_on(app_lib::ai::chat(&p, "只输出 JSON。", &user));
    match r {
        Ok(s) => { println!("len={} >>>{}<<<", s.chars().count(), s); }
        Err(e) => println!("ERR {e}"),
    }
}
