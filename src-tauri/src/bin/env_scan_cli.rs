// 命令行跑一次环境扫描（与设置页「环境扫描」同一套逻辑）
fn main() {
    let r = app_lib::env_scan_inner(true, None);
    println!("结论：{}", r.conclusion);
    for c in &r.checks {
        println!("[{}] {}：{}", c.status, c.label, c.detail);
    }
    for h in &r.hints {
        println!("提示：{h}");
    }
}
