// 查看 session.db 的持有进程（判断微信是否已登录并加载数据）
fn main() {
    let db = std::env::args().nth(1).unwrap_or_else(|| app_lib::diag::current_db_storage().into());
    let owners = app_lib::wechat::db_owner_pids(std::path::Path::new(&db));
    println!("db_owner_pids={owners:?}");
    for p in app_lib::wechat::find_weixin_pids() {
        println!("weixin pid {p}");
    }
}
