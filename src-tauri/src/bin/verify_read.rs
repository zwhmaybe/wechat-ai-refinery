// 版本升级后读取链路验证：会话列表 + 消息 dump（只读解密目录）
fn main() {
    let dec = std::path::PathBuf::from(std::env::args().nth(1).expect("dec_dir"));
    let sessions = app_lib::db::list_sessions(&dec).expect("list_sessions");
    println!("sessions={}", sessions.len());
    let mut sorted = sessions.clone();
    sorted.sort_by_key(|s| -s.msg_count);
    let s = &sorted[0];
    println!("top session: {} ({} msgs, id={})", s.name, s.msg_count, s.id);
    let msgs = app_lib::db::dump_group(&dec, &s.id).expect("dump_group");
    println!("dumped={} parsed={} last_kind={} last_time={}", msgs.len(), msgs.iter().filter(|m| m.parsed).count(), msgs.last().map(|m| m.kind.clone()).unwrap_or_default(), msgs.last().map(|m| m.time.clone()).unwrap_or_default());
}
