// 重启微信并从启动早期轮询抓 key（会杀微信进程）
use std::path::Path;
fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 { eprintln!("用法: restart_test <db_storage>"); std::process::exit(2); }
    let sigs = app_lib::wechat::build_sigs(Path::new(&args[1])).expect("build_sigs");
    println!("库 {} 个，结束微信…", sigs.len());
    let _ = std::process::Command::new("taskkill").args(["/IM","Weixin.exe","/F"]).output();
    std::thread::sleep(std::time::Duration::from_secs(3));
    let exe = app_lib::wechat::weixin_exe_path().expect("找不到 Weixin.exe");
    println!("启动 {:?}", exe);
    std::process::Command::new(&exe).spawn().expect("启动失败");
    let mut pid = None;
    for _ in 0..40 {
        if let Some(p) = app_lib::wechat::find_weixin_pid() { pid = Some(p); break; }
        std::thread::sleep(std::time::Duration::from_millis(800));
    }
    let pid = match pid { Some(p) => p, None => { eprintln!("未发现微信进程"); std::process::exit(1); } };
    println!("pid={pid}，请在手机上确认登录，开始轮询…");
    let keys = app_lib::wechat::poll_scan(pid, &sigs, 150);
    println!("命中 {}/{}", keys.len(), sigs.len());
    for s in &sigs { if let Some(k)=keys.get(&s.rel) { println!("  {} = {}", s.rel, k); } }
}
