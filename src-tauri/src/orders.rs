// 订单助手：AI 判断是否订单 → 结构化抽取 → 人工确认 → 客户档案 / 跟进提醒 / 导出
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{anyhow, Result};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use tauri::Emitter;

use crate::{ai, config, db};

static ORDER_BUSY: AtomicBool = AtomicBool::new(false);

/// 订单状态机：待确认 → 已确认 → 待收款 → 待发货 → 已发货 → 完成 / 取消
pub const STATUSES: [&str; 7] = [
    "pending_confirm",
    "confirmed",
    "awaiting_payment",
    "awaiting_ship",
    "shipped",
    "done",
    "cancelled",
];

pub fn db_path() -> PathBuf {
    config::config_dir().join("orders.db")
}
pub fn backups_dir() -> PathBuf {
    config::config_dir().join("backups")
}
pub fn exports_dir() -> PathBuf {
    config::config_dir().join("exports")
}

fn now_ts() -> i64 {
    chrono::Utc::now().timestamp()
}

fn gen_id(prefix: &str) -> String {
    let mut b = [0u8; 4];
    let _ = getrandom::fill(&mut b);
    format!(
        "{prefix}{}{:04x}",
        chrono::Local::now().format("%y%m%d%H%M%S"),
        u32::from_le_bytes(b) & 0xffff
    )
}

/// 账号隔离键：db_storage 的父目录名（wxid）
pub fn account_key(db_storage: &str) -> String {
    Path::new(db_storage)
        .parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| db_storage.to_string())
}

pub fn fmt_ts(ts: i64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

pub fn status_label(s: &str) -> &'static str {
    match s {
        "pending_confirm" => "待确认",
        "confirmed" => "已确认",
        "awaiting_payment" => "待收款",
        "awaiting_ship" => "待发货",
        "shipped" => "已发货",
        "done" => "完成",
        "cancelled" => "已取消",
        _ => "未知",
    }
}

fn conn() -> Result<Connection> {
    std::fs::create_dir_all(config::config_dir())?;
    let c = Connection::open(db_path())?;
    c.busy_timeout(std::time::Duration::from_millis(3000))?;
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS orders (
            id TEXT PRIMARY KEY,
            account TEXT NOT NULL DEFAULT '',
            session_id TEXT NOT NULL DEFAULT '',
            session_name TEXT NOT NULL DEFAULT '',
            customer_name TEXT NOT NULL DEFAULT '',
            phone TEXT NOT NULL DEFAULT '',
            address TEXT NOT NULL DEFAULT '',
            items TEXT NOT NULL DEFAULT '[]',
            total_amount REAL,
            delivery TEXT NOT NULL DEFAULT '',
            note TEXT NOT NULL DEFAULT '',
            source_msg_ids TEXT NOT NULL DEFAULT '[]',
            source_time INTEGER NOT NULL DEFAULT 0,
            status TEXT NOT NULL DEFAULT 'pending_confirm',
            confidence REAL,
            ai_reason TEXT NOT NULL DEFAULT '',
            version INTEGER NOT NULL DEFAULT 1,
            created_at INTEGER NOT NULL DEFAULT 0,
            updated_at INTEGER NOT NULL DEFAULT 0,
            confirmed_at INTEGER
        );
        CREATE TABLE IF NOT EXISTS customers (
            account TEXT NOT NULL DEFAULT '',
            session_id TEXT NOT NULL DEFAULT '',
            name TEXT NOT NULL DEFAULT '',
            phone TEXT NOT NULL DEFAULT '',
            address TEXT NOT NULL DEFAULT '',
            note TEXT NOT NULL DEFAULT '',
            last_contact_at INTEGER NOT NULL DEFAULT 0,
            updated_at INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (account, session_id)
        );
        CREATE TABLE IF NOT EXISTS analysis_cursor (
            account TEXT NOT NULL DEFAULT '',
            session_id TEXT NOT NULL DEFAULT '',
            last_ts INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (account, session_id)
        );
        CREATE TABLE IF NOT EXISTS order_versions (
            order_id TEXT NOT NULL,
            version INTEGER NOT NULL,
            data TEXT NOT NULL DEFAULT '{}',
            created_at INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (order_id, version)
        );",
    )?;
    // 旧库迁移（重复执行报错忽略）
    let _ = c.execute(
        "ALTER TABLE orders ADD COLUMN trigger_keyword TEXT NOT NULL DEFAULT ''",
        [],
    );
    let _ = c.execute(
        "ALTER TABLE orders ADD COLUMN order_no TEXT NOT NULL DEFAULT ''",
        [],
    );
    let _ = c.execute(
        "ALTER TABLE orders ADD COLUMN source TEXT NOT NULL DEFAULT 'ai'",
        [],
    );
    let _ = c.execute(
        "ALTER TABLE orders ADD COLUMN evidence TEXT NOT NULL DEFAULT ''",
        [],
    );
    let _ = c.execute(
        "ALTER TABLE orders ADD COLUMN version INTEGER NOT NULL DEFAULT 1",
        [],
    );
    Ok(c)
}

// ---------------- 数据结构 ----------------

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OrderItem {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub spec: String,
    #[serde(default)]
    pub qty: f64,
    #[serde(default)]
    pub price: Option<f64>,
    /// 数据来源：聊天[时间] 或 附件《文件名》
    #[serde(default)]
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Order {
    pub id: String,
    pub account: String,
    pub session_id: String,
    pub session_name: String,
    /// 用户自填单号（可空，界面回退显示 id 后 6 位）
    pub order_no: String,
    pub customer_name: String,
    pub phone: String,
    pub address: String,
    pub items: Vec<OrderItem>,
    pub total_amount: Option<f64>,
    pub delivery: String,
    pub note: String,
    pub source_msg_ids: Vec<i64>,
    pub source_time: i64,
    pub status: String,
    pub confidence: Option<f64>,
    pub ai_reason: String,
    /// 命中后触发 AI 分析的关键词（手动分析为空）
    pub trigger_keyword: String,
    /// ai | manual
    pub source: String,
    /// 数据来源（JSON 数组：[{field, source}]）
    #[serde(default)]
    pub evidence: String,
    /// 分析版本号：一次分析 = 一个版本（重新生成为 +1，旧版存 order_versions）
    #[serde(default)]
    pub version: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub confirmed_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OrderPatch {
    pub order_no: Option<String>,
    pub customer_name: Option<String>,
    pub phone: Option<String>,
    pub address: Option<String>,
    pub items: Option<Vec<OrderItem>>,
    pub total_amount: Option<f64>,
    pub delivery: Option<String>,
    pub note: Option<String>,
    pub status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Customer {
    pub account: String,
    pub session_id: String,
    pub name: String,
    pub phone: String,
    pub address: String,
    pub note: String,
    pub last_contact_at: i64,
    pub updated_at: i64,
    pub order_count: i64,
    pub total_amount: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Reminder {
    pub kind: String,
    pub level: String,
    pub order_id: String,
    pub title: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AnalyzeResult {
    pub is_order: bool,
    pub confidence: f64,
    pub reason: String,
    pub order: Option<Order>,
    pub analyzed: usize,
    pub raw: String,
    /// 命中触发 AI 分析的关键词（手动分析为 null）
    pub keyword: Option<String>,
}

const ORDER_COLS: &str = "id,account,session_id,session_name,order_no,customer_name,phone,address,items,total_amount,delivery,note,source_msg_ids,source_time,status,confidence,ai_reason,trigger_keyword,source,evidence,version,created_at,updated_at,confirmed_at";

fn row_to_order(r: &rusqlite::Row) -> rusqlite::Result<Order> {
    let items: String = r.get("items")?;
    let ids: String = r.get("source_msg_ids")?;
    Ok(Order {
        id: r.get("id")?,
        account: r.get("account")?,
        session_id: r.get("session_id")?,
        session_name: r.get("session_name")?,
        order_no: r.get("order_no")?,
        customer_name: r.get("customer_name")?,
        phone: r.get("phone")?,
        address: r.get("address")?,
        items: serde_json::from_str(&items).unwrap_or_default(),
        total_amount: r.get("total_amount")?,
        delivery: r.get("delivery")?,
        note: r.get("note")?,
        source_msg_ids: serde_json::from_str(&ids).unwrap_or_default(),
        source_time: r.get("source_time")?,
        status: r.get("status")?,
        confidence: r.get("confidence")?,
        ai_reason: r.get("ai_reason")?,
        trigger_keyword: r.get("trigger_keyword")?,
        source: r.get("source")?,
        evidence: r.get("evidence")?,
        version: r.get("version")?,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
        confirmed_at: r.get("confirmed_at")?,
    })
}

fn get_order(c: &Connection, id: &str) -> Result<Order> {
    let sql = format!("SELECT {ORDER_COLS} FROM orders WHERE id = ?1");
    c.query_row(&sql, params![id], row_to_order)
        .map_err(|e| anyhow!("订单不存在：{e}"))
}

fn save_order(c: &Connection, o: &Order) -> Result<()> {
    c.execute(
        "UPDATE orders SET session_name=?2, order_no=?3, customer_name=?4, phone=?5, address=?6,
            items=?7, total_amount=?8, delivery=?9, note=?10, evidence=?11, version=?12, status=?13,
            confidence=?14, ai_reason=?15, updated_at=?16, confirmed_at=?17 WHERE id=?1",
        params![
            o.id,
            o.session_name,
            o.order_no,
            o.customer_name,
            o.phone,
            o.address,
            serde_json::to_string(&o.items)?,
            o.total_amount,
            o.delivery,
            o.note,
            o.evidence,
            o.version,
            o.status,
            o.confidence,
            o.ai_reason,
            o.updated_at,
            o.confirmed_at
        ],
    )?;
    Ok(())
}

fn apply_patch(o: &mut Order, p: OrderPatch) {
    if let Some(v) = p.order_no {
        o.order_no = v;
    }
    if let Some(v) = p.customer_name {
        o.customer_name = v;
    }
    if let Some(v) = p.phone {
        o.phone = v;
    }
    if let Some(v) = p.address {
        o.address = v;
    }
    if let Some(v) = p.items {
        o.items = v;
    }
    if let Some(v) = p.total_amount {
        o.total_amount = Some(v);
    }
    if let Some(v) = p.delivery {
        o.delivery = v;
    }
    if let Some(v) = p.note {
        o.note = v;
    }
    if let Some(v) = p.status {
        if STATUSES.contains(&v.as_str()) {
            o.status = v;
        }
    }
}

// ---------------- 订单 CRUD ----------------

#[tauri::command]
pub fn list_orders(
    account: Option<String>,
    status: Option<String>,
    query: Option<String>,
    sort: Option<String>,
    from_ts: Option<i64>,
) -> Result<Vec<Order>, String> {
    let c = conn().map_err(|e| e.to_string())?;
    let mut sql = format!("SELECT {ORDER_COLS} FROM orders WHERE 1=1");
    let mut vals: Vec<String> = Vec::new();
    if let Some(a) = account.filter(|s| !s.trim().is_empty()) {
        sql.push_str(" AND account = ?");
        vals.push(a);
    }
    if let Some(st) = status.filter(|s| !s.trim().is_empty() && s != "all") {
        sql.push_str(" AND status = ?");
        vals.push(st);
    }
    if let Some(ts) = from_ts.filter(|t| *t > 0) {
        sql.push_str(" AND created_at >= ?");
        vals.push(ts.to_string());
    }
    if let Some(q) = query.filter(|s| !s.trim().is_empty()) {
        sql.push_str(" AND (session_name LIKE ? OR customer_name LIKE ? OR phone LIKE ? OR address LIKE ? OR items LIKE ? OR note LIKE ? OR id LIKE ? OR order_no LIKE ?)");
        let like = format!("%{q}%");
        for _ in 0..8 {
            vals.push(like.clone());
        }
    }
    if sort.as_deref() == Some("amount") {
        sql.push_str(" ORDER BY (total_amount IS NULL) ASC, total_amount DESC, created_at DESC LIMIT 500");
    } else {
        sql.push_str(" ORDER BY created_at DESC LIMIT 500");
    }
    let mut stmt = c.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(vals.iter()), row_to_order)
        .map_err(|e| e.to_string())?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn confirm_order(id: String, patch: Option<OrderPatch>) -> Result<Order, String> {
    let c = conn().map_err(|e| e.to_string())?;
    let mut o = get_order(&c, &id).map_err(|e| e.to_string())?;
    if let Some(p) = patch {
        apply_patch(&mut o, p);
    }
    if o.status == "pending_confirm" || !STATUSES.contains(&o.status.as_str()) {
        o.status = "confirmed".into();
    }
    if o.confirmed_at.is_none() {
        o.confirmed_at = Some(now_ts());
    }
    o.updated_at = now_ts();
    save_order(&c, &o).map_err(|e| e.to_string())?;
    auto_backup();
    fire_webhook(&o);
    Ok(o)
}

#[tauri::command]
pub fn update_order(id: String, patch: OrderPatch) -> Result<Order, String> {
    let c = conn().map_err(|e| e.to_string())?;
    let mut o = get_order(&c, &id).map_err(|e| e.to_string())?;
    apply_patch(&mut o, patch);
    o.updated_at = now_ts();
    save_order(&c, &o).map_err(|e| e.to_string())?;
    auto_backup();
    Ok(o)
}

#[tauri::command]
pub fn set_order_status(id: String, status: String) -> Result<Order, String> {
    if !STATUSES.contains(&status.as_str()) {
        return Err(format!("未知订单状态：{status}"));
    }
    let c = conn().map_err(|e| e.to_string())?;
    let mut o = get_order(&c, &id).map_err(|e| e.to_string())?;
    if status == "confirmed" && o.confirmed_at.is_none() {
        o.confirmed_at = Some(now_ts());
    }
    o.status = status;
    o.updated_at = now_ts();
    save_order(&c, &o).map_err(|e| e.to_string())?;
    auto_backup();
    if o.status == "confirmed" {
        fire_webhook(&o);
    }
    Ok(o)
}

#[tauri::command]
pub fn delete_order(id: String) -> Result<(), String> {
    let c = conn().map_err(|e| e.to_string())?;
    c.execute("DELETE FROM orders WHERE id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    auto_backup();
    Ok(())
}

/// 批量标记处理完成（当前列表不再显示，进入历史记录）
#[tauri::command]
pub fn complete_orders(ids: Vec<String>) -> Result<usize, String> {
    if ids.is_empty() {
        return Ok(0);
    }
    let c = conn().map_err(|e| e.to_string())?;
    let now = now_ts();
    let mut n = 0usize;
    for id in ids {
        if let Ok(k) = c.execute(
            "UPDATE orders SET status = 'done', updated_at = ?1 WHERE id = ?2 AND status != 'done'",
            params![now, id],
        ) {
            n += k;
        }
    }
    auto_backup();
    Ok(n)
}

// ---------------- 客户档案 ----------------

#[tauri::command]
pub fn list_customers(account: Option<String>) -> Result<Vec<Customer>, String> {
    let c = conn().map_err(|e| e.to_string())?;
    let mut sql = String::from(
        "SELECT account, session_id, name, phone, address, note, last_contact_at, updated_at FROM customers WHERE 1=1",
    );
    let mut vals: Vec<String> = Vec::new();
    if let Some(a) = account.filter(|s| !s.trim().is_empty()) {
        sql.push_str(" AND account = ?");
        vals.push(a);
    }
    sql.push_str(" ORDER BY last_contact_at DESC LIMIT 300");
    let mut stmt = c.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(vals.iter()), |r| {
            Ok(Customer {
                account: r.get(0)?,
                session_id: r.get(1)?,
                name: r.get(2)?,
                phone: r.get(3)?,
                address: r.get(4)?,
                note: r.get(5)?,
                last_contact_at: r.get(6)?,
                updated_at: r.get(7)?,
                order_count: 0,
                total_amount: 0.0,
            })
        })
        .map_err(|e| e.to_string())?;
    let mut out: Vec<Customer> = rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    for cu in out.iter_mut() {
        if let Ok((n, amt)) = c.query_row(
            "SELECT COUNT(*), COALESCE(SUM(total_amount), 0) FROM orders WHERE account = ?1 AND session_id = ?2 AND status != 'cancelled'",
            params![cu.account, cu.session_id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)),
        ) {
            cu.order_count = n;
            cu.total_amount = amt;
        }
    }
    Ok(out)
}

#[tauri::command]
pub fn update_customer(
    account: String,
    session_id: String,
    name: Option<String>,
    phone: Option<String>,
    address: Option<String>,
    note: Option<String>,
) -> Result<Customer, String> {
    let c = conn().map_err(|e| e.to_string())?;
    let now = now_ts();
    c.execute(
        "INSERT INTO customers(account, session_id, name, phone, address, note, last_contact_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)
         ON CONFLICT(account, session_id) DO UPDATE SET
           name = CASE WHEN excluded.name <> '' THEN excluded.name ELSE customers.name END,
           phone = CASE WHEN excluded.phone <> '' THEN excluded.phone ELSE customers.phone END,
           address = CASE WHEN excluded.address <> '' THEN excluded.address ELSE customers.address END,
           note = CASE WHEN excluded.note <> '' THEN excluded.note ELSE customers.note END,
           updated_at = excluded.updated_at",
        params![
            account,
            session_id,
            name.unwrap_or_default(),
            phone.unwrap_or_default(),
            address.unwrap_or_default(),
            note.unwrap_or_default(),
            now
        ],
    )
    .map_err(|e| e.to_string())?;
    let mut cu: Customer = c
        .query_row(
            "SELECT account, session_id, name, phone, address, note, last_contact_at, updated_at FROM customers WHERE account=?1 AND session_id=?2",
            params![account, session_id],
            |r| {
                Ok(Customer {
                    account: r.get(0)?,
                    session_id: r.get(1)?,
                    name: r.get(2)?,
                    phone: r.get(3)?,
                    address: r.get(4)?,
                    note: r.get(5)?,
                    last_contact_at: r.get(6)?,
                    updated_at: r.get(7)?,
                    order_count: 0,
                    total_amount: 0.0,
                })
            },
        )
        .map_err(|e| e.to_string())?;
    if let Ok((n, amt)) = c.query_row(
        "SELECT COUNT(*), COALESCE(SUM(total_amount), 0) FROM orders WHERE account = ?1 AND session_id = ?2 AND status != 'cancelled'",
        params![cu.account, cu.session_id],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)),
    ) {
        cu.order_count = n;
        cu.total_amount = amt;
    }
    Ok(cu)
}

fn upsert_customer_from_order(c: &Connection, o: &Order) -> Result<()> {
    let name = if !o.customer_name.is_empty() {
        o.customer_name.clone()
    } else {
        o.session_name.clone()
    };
    c.execute(
        "INSERT INTO customers(account, session_id, name, phone, address, last_contact_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(account, session_id) DO UPDATE SET
           name = CASE WHEN excluded.name <> '' THEN excluded.name ELSE customers.name END,
           phone = CASE WHEN excluded.phone <> '' THEN excluded.phone ELSE customers.phone END,
           address = CASE WHEN excluded.address <> '' THEN excluded.address ELSE customers.address END,
           last_contact_at = MAX(customers.last_contact_at, excluded.last_contact_at),
           updated_at = excluded.updated_at",
        params![
            o.account,
            o.session_id,
            name,
            o.phone,
            o.address,
            o.source_time,
            now_ts()
        ],
    )?;
    Ok(())
}

// ---------------- 跟进提醒 ----------------

#[tauri::command]
pub fn list_reminders(account: Option<String>) -> Result<Vec<Reminder>, String> {
    let c = conn().map_err(|e| e.to_string())?;
    let hours = config::load().order_followup_hours.max(1) as i64;
    let now = now_ts();
    let mut sql = format!(
        "SELECT {ORDER_COLS} FROM orders WHERE status != 'done' AND status != 'cancelled' AND status != 'rejected'"
    );
    let mut vals: Vec<String> = Vec::new();
    if let Some(a) = account.filter(|s| !s.trim().is_empty()) {
        sql.push_str(" AND account = ?");
        vals.push(a);
    }
    sql.push_str(" ORDER BY created_at DESC LIMIT 500");
    let mut stmt = c.prepare(&sql).map_err(|e| e.to_string())?;
    let orders: Vec<Order> = stmt
        .query_map(rusqlite::params_from_iter(vals.iter()), row_to_order)
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for o in orders {
        if o.status == "pending_confirm" {
            out.push(Reminder {
                kind: "pending_confirm".into(),
                level: "warn".into(),
                order_id: o.id.clone(),
                title: format!("订单待确认 · {}", o.session_name),
                text: format!("创建于 {}，等待人工确认", fmt_ts(o.created_at)),
            });
            continue;
        }
        if now - o.updated_at > hours * 3600 {
            out.push(Reminder {
                kind: "overdue".into(),
                level: "fail".into(),
                order_id: o.id.clone(),
                title: format!("跟进超时（{} 小时）· {}", hours, o.session_name),
                text: format!(
                    "状态「{}」自 {} 起未更新",
                    status_label(&o.status),
                    fmt_ts(o.updated_at)
                ),
            });
        }
    }
    Ok(out)
}

// ---------------- 导出 / 备份 / webhook ----------------

// ---------------- 统计 / 来源消息 / 手动建单 ----------------

fn start_of_day() -> i64 {
    use chrono::TimeZone;
    let now = chrono::Local::now();
    let d = now.date_naive().and_hms_opt(0, 0, 0).unwrap_or_default();
    chrono::Local
        .from_local_datetime(&d)
        .single()
        .map(|x| x.timestamp())
        .unwrap_or_else(|| now.timestamp())
}

fn start_of_week() -> i64 {
    use chrono::{Datelike, Duration, TimeZone};
    let now = chrono::Local::now();
    let days = now.weekday().num_days_from_monday() as i64;
    let d0 = now.date_naive() - Duration::days(days);
    let d = d0.and_hms_opt(0, 0, 0).unwrap_or_default();
    chrono::Local
        .from_local_datetime(&d)
        .single()
        .map(|x| x.timestamp())
        .unwrap_or_else(|| now.timestamp())
}

fn sum_since(c: &Connection, since: i64, acc: Option<&str>) -> Result<(i64, f64)> {
    let row = match acc {
        Some(a) => c.query_row(
            "SELECT COUNT(*), COALESCE(SUM(total_amount),0) FROM orders WHERE created_at >= ?1 AND status != 'cancelled' AND account = ?2",
            params![since, a],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)),
        )?,
        None => c.query_row(
            "SELECT COUNT(*), COALESCE(SUM(total_amount),0) FROM orders WHERE created_at >= ?1 AND status != 'cancelled'",
            params![since],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)),
        )?,
    };
    Ok(row)
}

#[derive(Debug, Clone, Serialize)]
pub struct OrderStats {
    pub today_count: i64,
    pub today_amount: f64,
    pub week_count: i64,
    pub week_amount: f64,
    pub pending_confirm: i64,
    pub awaiting_payment: i64,
    pub awaiting_ship: i64,
    pub shipped: i64,
}

#[tauri::command]
pub fn order_stats(account: Option<String>) -> Result<OrderStats, String> {
    let c = conn().map_err(|e| e.to_string())?;
    let acc = account.filter(|s| !s.trim().is_empty());
    let (today_count, today_amount) =
        sum_since(&c, start_of_day(), acc.as_deref()).map_err(|e| e.to_string())?;
    let (week_count, week_amount) =
        sum_since(&c, start_of_week(), acc.as_deref()).map_err(|e| e.to_string())?;
    let mut st = OrderStats {
        today_count,
        today_amount,
        week_count,
        week_amount,
        pending_confirm: 0,
        awaiting_payment: 0,
        awaiting_ship: 0,
        shipped: 0,
    };
    for status in ["pending_confirm", "awaiting_payment", "awaiting_ship", "shipped"] {
        let n: i64 = match acc.as_deref() {
            Some(a) => c
                .query_row(
                    "SELECT COUNT(*) FROM orders WHERE status = ?1 AND account = ?2",
                    params![status, a],
                    |r| r.get(0),
                )
                .unwrap_or(0),
            None => c
                .query_row(
                    "SELECT COUNT(*) FROM orders WHERE status = ?1",
                    params![status],
                    |r| r.get(0),
                )
                .unwrap_or(0),
        };
        match status {
            "pending_confirm" => st.pending_confirm = n,
            "awaiting_payment" => st.awaiting_payment = n,
            "awaiting_ship" => st.awaiting_ship = n,
            "shipped" => st.shipped = n,
            _ => {}
        }
    }
    Ok(st)
}

#[derive(Debug, Clone, Serialize)]
pub struct OrderMessageView {
    pub local_id: i64,
    pub time: String,
    pub sender: String,
    pub kind: String,
    pub body: String,
}

/// 订单的来源消息（AI 抽取时引用过的那几条；无引用时取来源时间前最近 8 条）
#[tauri::command]
pub fn order_messages(order_id: String, dec_dir: String) -> Result<Vec<OrderMessageView>, String> {
    let c = conn().map_err(|e| e.to_string())?;
    let o = get_order(&c, &order_id).map_err(|e| e.to_string())?;
    if o.session_id.trim().is_empty() {
        return Ok(Vec::new());
    }
    let dec = PathBuf::from(dec_dir);
    let all = db::dump_group(&dec, &o.session_id).map_err(|e| e.to_string())?;
    let ids: std::collections::HashSet<i64> = o.source_msg_ids.iter().copied().collect();
    let mut selected: Vec<db::Msg> = all
        .iter()
        .filter(|m| ids.contains(&m.local_id))
        .cloned()
        .collect();
    if selected.is_empty() && o.source_time > 0 {
        let mut nearby: Vec<db::Msg> = all
            .into_iter()
            .filter(|m| m.ts <= o.source_time)
            .collect();
        if nearby.len() > 8 {
            nearby = nearby[nearby.len() - 8..].to_vec();
        }
        selected = nearby;
    }
    Ok(selected
        .into_iter()
        .map(|m| OrderMessageView {
            local_id: m.local_id,
            time: m.time,
            sender: m.sender,
            kind: m.kind,
            body: m.body,
        })
        .collect())
}

/// 对提取弹窗里勾选的消息做一次 AI 提炼（订单清洗模板；勾选消息里的附件正文一并解析）
#[tauri::command]
pub async fn refine_order_messages(
    app: tauri::AppHandle,
    order_id: String,
    dec_dir: String,
    db_storage: Option<String>,
    message_ids: Vec<i64>,
    provider_id: Option<String>,
) -> Result<String, String> {
    refine_order_messages_impl(Some(app), order_id, dec_dir, db_storage, message_ids, provider_id).await
}

/// 提炼实现（命令层传 AppHandle 发进度；诊断 bin 可传 None）
pub async fn refine_order_messages_impl(
    app: Option<tauri::AppHandle>,
    order_id: String,
    dec_dir: String,
    db_storage: Option<String>,
    message_ids: Vec<i64>,
    provider_id: Option<String>,
) -> Result<String, String> {
    let app_opt = app;
    let t_start = std::time::Instant::now();
    emit_refine(&app_opt, "read", 4.0, "正在读取选中消息…");
    let c = conn().map_err(|e| e.to_string())?;
    let o = get_order(&c, &order_id).map_err(|e| e.to_string())?;
    let dec = PathBuf::from(&dec_dir);
    let all = db::dump_group(&dec, &o.session_id).map_err(|e| e.to_string())?;
    let ids: std::collections::HashSet<i64> = message_ids.into_iter().collect();
    let selected: Vec<db::Msg> = all.into_iter().filter(|m| ids.contains(&m.local_id)).collect();
    if selected.is_empty() {
        return Err("请先勾选要提炼的消息".into());
    }
    let n_attach = selected.iter().filter(|m| m.file_name.is_some()).count();
    let n_img = selected.iter().filter(|m| m.kind == "图片").count();
    let n_voice = selected.iter().filter(|m| m.kind == "语音").count();
    emit_refine(
        &app_opt,
        "read",
        10.0,
        &format!("已读取 {} 条消息（附件 {}、图片 {}、语音 {}）", selected.len(), n_attach, n_img, n_voice),
    );
    let timeline = db::render_timeline(&selected);
    emit_refine(&app_opt, "attach", 18.0, "正在解析附件正文（xls / pdf / docx…）…");
    let provider =
        resolve_provider(provider_id.as_deref().unwrap_or("")).map_err(|e| e.to_string())?;
    let cfg = config::load();
    let custom = !cfg.order_prompt.trim().is_empty();
    let sys = if custom {
        cfg.order_prompt.clone()
    } else {
        default_order_prompt()
    };
    let timeline_txt = truncate_chars(&timeline, 30000);
    // 勾选的消息里带附件的话，一并解析正文（pdf / xls / xlsx / docx / 文本…）
    let attach_text =
        collect_attachment_texts(db_storage.as_deref().unwrap_or(""), &dec, &selected);
    emit_refine(
        &app_opt,
        "attach",
        30.0,
        &format!("附件解析完成（{} 字）", attach_text.chars().count()),
    );
    emit_refine(&app_opt, "image", 36.0, "正在解密聊天图片 / 视频封面…");
    let images = collect_message_images(
        db_storage.as_deref().unwrap_or(""),
        &dec,
        &o.session_id,
        &selected,
    );
    let img_block = image_block(&images);
    emit_refine(
        &app_opt,
        "image",
        48.0,
        &format!("图片就绪（{} 张，将随消息一起送 AI 识别）", images.len()),
    );
    if n_voice > 0 {
        emit_refine(&app_opt, "voice", 52.0, &format!("正在转写 {n_voice} 条语音…"));
    }
    let voice_texts = collect_voice_texts(&dec, &o.session_id, &selected).await;
    let voice_blk = voice_block(&voice_texts);
    if n_voice > 0 {
        emit_refine(
            &app_opt,
            "voice",
            58.0,
            &format!("语音转写完成（成功 {} 条）", voice_texts.len()),
        );
    }
    let attach_block = if attach_text.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\n\n【附件正文】（消息里直接提供的附件，已解析）\n{}",
            attach_text
        )
    };
    let user = if custom {
        format!(
            "客户会话：{}\n【消息时间线】\n{}{}{}{}",
            o.session_name, timeline_txt, attach_block, img_block, voice_blk
        )
    } else {
        format!(
            "客户会话：{}\n【消息时间线】\n{}{}{}{}\n\n【任务】把上面聊天里与订单有关的信息清洗后填入下面的 JSON 模板（聊天文本与附件正文都要看，附件通常是采购单/订单明细）。只输出 JSON 对象本身，不要解释、不要 markdown、不要其他文字：\n{}\n规则：只基于原文，不要编造；抽不到的字段用空字符串 / 0 / null；金额单位元，数量用数字，不确定的价格填 null；即使看起来不像订单也照常输出完整 JSON（is_order=false，order 字段留空）。\n订单判定（先判再清洗）：\n- is_order=true：出现明确的新采购/下单/要货/订货需求（买什么、数量、价格或交期等，含随附采购单附件）。\n- is_order=false：招聘求职、广告促销、群聊闲聊、询价未定、售后退换货、催款、订单取消/变更/物流通知——只是提到“订单/采购/下单”字样但不是在下一笔新单。\n- 拿不准时 is_order=false，reason 写清原因。\n来源与精准要求：\n1. 每条商品明细的 source 必须写清来自哪条聊天（带时间）还是哪个附件（带文件名）；客户/电话/地址/交期/总金额/备注每个字段都在 evidence 里给出处。\n2. 不同来源不要混成一张单：聊天里口头说的与附件采购单分开标注来源，不要合在一起；附件只如实标注其单号与出处。\n3. 数字必须与原文一致：单价×数量=小计、合计=各小计之和；对不上或原文没有的填 null，并在备注说明。\n4. 严格按原文：每条明细必须能在聊天文本或附件正文里逐字对上（商品名/规格/数量/单价），不得推测、补全或合并原文没写的规格/数量/价格；原文没有的字段留 null/空字符串，并在备注写明“原文未写…”。\n5. 精简输出：reason / summary / note 每项不超过 120 字，只写关键点，不复述原文；JSON 必须完整闭合，不能被截断。",
            o.session_name, timeline_txt, attach_block, img_block, voice_blk, ORDER_JSON_TEMPLATE
        )
    };
    emit_refine(
        &app_opt,
        "ai",
        62.0,
        &format!(
            "AI 正在清洗订单（模型 {}，约 10–30 秒）…",
            if provider.model.trim().is_empty() { "默认" } else { provider.model.as_str() }
        ),
    );
    let raw = order_ai_chat(&provider, &sys, &user, &images)
        .await
        .map_err(|e| e.to_string())?;
    emit_refine(
        &app_opt,
        "ai",
        94.0,
        &format!("AI 返回 {} 字，正在解析…", raw.chars().count()),
    );
    log::info!("订单提炼完成：耗时 {:?}，消息 {} 条", t_start.elapsed(), selected.len());
    emit_refine(
        &app_opt,
        "done",
        100.0,
        &format!("提炼完成，用时 {:.1} 秒", t_start.elapsed().as_secs_f64()),
    );
    Ok(raw)
}

/// 重新生成：对指定订单重新跑一遍 AI 清洗（带附件），覆盖内容并回到「待确认」
#[tauri::command]
pub async fn regenerate_order(
    app: tauri::AppHandle,
    order_id: String,
    dec_dir: String,
    db_storage: Option<String>,
    provider_id: Option<String>,
) -> Result<Order, String> {
    regenerate_order_impl(Some(app), order_id, dec_dir, db_storage, provider_id).await
}

/// 重新生成实现（命令层传 AppHandle 发进度；诊断 bin 可传 None）
pub async fn regenerate_order_impl(
    app: Option<tauri::AppHandle>,
    order_id: String,
    dec_dir: String,
    db_storage: Option<String>,
    provider_id: Option<String>,
) -> Result<Order, String> {
    let app_opt = app;
    let t_start = std::time::Instant::now();
    emit_refine(&app_opt, "read", 4.0, "正在读取订单来源消息…");
    let c = conn().map_err(|e| e.to_string())?;
    let mut o = get_order(&c, &order_id).map_err(|e| e.to_string())?;
    let dec = PathBuf::from(&dec_dir);
    let all = db::dump_group(&dec, &o.session_id).map_err(|e| e.to_string())?;
    let ids: std::collections::HashSet<i64> = o.source_msg_ids.iter().copied().collect();
    let mut msgs: Vec<db::Msg> = all
        .into_iter()
        .filter(|m| ids.contains(&m.local_id))
        .collect();
    if msgs.is_empty() {
        let mut all2 = db::dump_group(&dec, &o.session_id).map_err(|e| e.to_string())?;
        all2.retain(|m| m.ts <= o.source_time);
        if all2.len() > 80 {
            all2 = all2[all2.len() - 80..].to_vec();
        }
        msgs = all2;
    }
    if msgs.is_empty() {
        return Err("没有可重新生成的消息".into());
    }
    let timeline = db::render_timeline(&msgs);
    emit_refine(&app_opt, "attach", 16.0, "正在解析附件正文…");
    let provider =
        resolve_provider(provider_id.as_deref().unwrap_or("")).map_err(|e| e.to_string())?;
    let cfg = config::load();
    let custom = !cfg.order_prompt.trim().is_empty();
    let sys = if custom {
        cfg.order_prompt.clone()
    } else {
        default_order_prompt()
    };
    let timeline_txt = truncate_chars(&timeline, 30000);
    let attach_text =
        collect_attachment_texts(db_storage.as_deref().unwrap_or(""), &dec, &msgs);
    emit_refine(&app_opt, "attach", 28.0, "附件解析完成");
    let images = collect_message_images(
        db_storage.as_deref().unwrap_or(""),
        &dec,
        &o.session_id,
        &msgs,
    );
    let img_block = image_block(&images);
    emit_refine(&app_opt, "image", 42.0, &format!("图片就绪（{} 张）", images.len()));
    let voice_texts = collect_voice_texts(&dec, &o.session_id, &msgs).await;
    let voice_blk = voice_block(&voice_texts);
    let attach_block = if attach_text.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\n\n【附件正文】（消息里直接提供的附件，已解析）\n{}",
            attach_text
        )
    };
    let user = if custom {
        format!(
            "客户会话：{}\n【消息时间线】\n{}{}{}{}",
            o.session_name, timeline_txt, attach_block, img_block, voice_blk
        )
    } else {
        format!(
            "客户会话：{}\n【消息时间线】\n{}{}{}{}\n\n【任务】把上面聊天里与订单有关的信息清洗后填入下面的 JSON 模板（聊天文本与附件正文都要看，附件通常是采购单/订单明细）。只输出 JSON 对象本身，不要解释、不要 markdown、不要其他文字：\n{}\n规则：只基于原文，不要编造；抽不到的字段用空字符串 / 0 / null；金额单位元，数量用数字，不确定的价格填 null；即使看起来不像订单也照常输出完整 JSON（is_order=false，order 字段留空）。\n订单判定（先判再清洗）：\n- is_order=true：出现明确的新采购/下单/要货/订货需求（买什么、数量、价格或交期等，含随附采购单附件）。\n- is_order=false：招聘求职、广告促销、群聊闲聊、询价未定、售后退换货、催款、订单取消/变更/物流通知——只是提到“订单/采购/下单”字样但不是在下一笔新单。\n- 拿不准时 is_order=false，reason 写清原因。\n来源与精准要求：\n1. 每条商品明细的 source 必须写清来自哪条聊天（带时间）还是哪个附件（带文件名）；客户/电话/地址/交期/总金额/备注每个字段都在 evidence 里给出处。\n2. 不同来源不要混成一张单：聊天里口头说的与附件采购单分开标注来源，不要合在一起；附件只如实标注其单号与出处。\n3. 数字必须与原文一致：单价×数量=小计、合计=各小计之和；对不上或原文没有的填 null，并在备注说明。\n4. 严格按原文：每条明细必须能在聊天文本或附件正文里逐字对上（商品名/规格/数量/单价），不得推测、补全或合并原文没写的规格/数量/价格；原文没有的字段留 null/空字符串，并在备注写明“原文未写…”。\n5. 精简输出：reason / summary / note 每项不超过 120 字，只写关键点，不复述原文；JSON 必须完整闭合，不能被截断。",
            o.session_name, timeline_txt, attach_block, img_block, voice_blk, ORDER_JSON_TEMPLATE
        )
    };
    emit_refine(&app_opt, "ai", 62.0, "AI 正在重新清洗订单（约 10–30 秒）…");
    let raw = order_ai_chat(&provider, &sys, &user, &images)
        .await
        .map_err(|e| e.to_string())?;
    emit_refine(&app_opt, "ai", 94.0, "AI 返回，正在解析…");
    let now = now_ts();
    if o.version < 1 {
        o.version = 1;
    }
    // 旧版快照留档：一次分析 = 一个版本
    let _ = c.execute(
        "INSERT OR REPLACE INTO order_versions(order_id, version, data, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![o.id, o.version, order_snapshot(&o), now],
    );
    let next_version = o.version + 1;
    let mut is_order = true;
    match parse_ai_json(&raw) {
        Some(v) => {
            let (ord, confidence, reason, parsed) =
                order_from_ai(&v, &o.account, &o.session_id, &o.session_name, &msgs);
            is_order = ord;
            o.confidence = confidence;
            o.ai_reason = reason;
            o.customer_name = parsed.customer_name;
            o.phone = parsed.phone;
            o.address = parsed.address;
            o.items = parsed.items;
            o.total_amount = parsed.total_amount;
            o.delivery = parsed.delivery;
            o.note = parsed.note;
            o.evidence = parsed.evidence;
        }
        None => {
            is_order = false;
            o.ai_reason = "AI 未按 JSON 返回，原文已存入备注".into();
            o.note = truncate_chars(raw.trim(), 1000);
        }
    }
    o.status = if is_order { "pending_confirm".into() } else { "rejected".into() };
    o.version = next_version;
    o.updated_at = now;
    o.confirmed_at = None;
    save_order(&c, &o).map_err(|e| e.to_string())?;
    auto_backup();
    log::info!("订单重新生成完成：耗时 {:?}", t_start.elapsed());
    emit_refine(&app_opt, "done", 100.0, &format!("重新生成完成，用时 {:.1} 秒", t_start.elapsed().as_secs_f64()));
    Ok(o)
}

/// 订单当前内容快照（供版本历史）
fn order_snapshot(o: &Order) -> String {
    let ev: serde_json::Value =
        serde_json::from_str(&o.evidence).unwrap_or(serde_json::Value::Null);
    serde_json::json!({
        "customer_name": o.customer_name,
        "phone": o.phone,
        "address": o.address,
        "items": o.items,
        "total_amount": o.total_amount,
        "delivery": o.delivery,
        "note": o.note,
        "summary": o.ai_reason,
        "evidence": ev,
        "status": o.status,
    })
    .to_string()
}

#[derive(Debug, Clone, Serialize)]
pub struct OrderVersionView {
    pub version: i64,
    pub created_at: i64,
    pub is_current: bool,
    pub status: String,
    pub data: String,
}

/// 订单版本历史：当前版 + 历史快照（一次分析 = 一个版本）
#[tauri::command]
pub fn order_versions(order_id: String) -> Result<Vec<OrderVersionView>, String> {
    let c = conn().map_err(|e| e.to_string())?;
    let o = get_order(&c, &order_id).map_err(|e| e.to_string())?;
    let cur_v = o.version.max(1);
    let mut out = vec![OrderVersionView {
        version: cur_v,
        created_at: o.updated_at,
        is_current: true,
        status: o.status.clone(),
        data: order_snapshot(&o),
    }];
    let mut stmt = c
        .prepare("SELECT version, data, created_at FROM order_versions WHERE order_id = ?1 ORDER BY version DESC")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![order_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    for row in rows.flatten() {
        if row.0 == cur_v {
            continue;
        }
        out.push(OrderVersionView {
            version: row.0,
            created_at: row.2,
            is_current: false,
            status: "历史".into(),
            data: row.1,
        });
    }
    Ok(out)
}

/// 手动新建订单（详情表单填写后提交）
#[tauri::command]
pub fn create_order(
    db_storage: String,
    session_id: String,
    session_name: String,
    patch: OrderPatch,
) -> Result<Order, String> {
    let now = now_ts();
    let mut o = Order {
        id: gen_id("ORD"),
        account: account_key(&db_storage),
        session_id,
        session_name,
        order_no: String::new(),
        customer_name: String::new(),
        phone: String::new(),
        address: String::new(),
        items: Vec::new(),
        total_amount: None,
        delivery: String::new(),
        note: String::new(),
        source_msg_ids: Vec::new(),
        source_time: 0,
        status: "pending_confirm".into(),
        confidence: None,
        ai_reason: "手动新建".into(),
        trigger_keyword: String::new(),
        source: "manual".into(),
        evidence: String::new(),
        version: 1,
        created_at: now,
        updated_at: now,
        confirmed_at: None,
    };
    apply_patch(&mut o, patch);
    let c = conn().map_err(|e| e.to_string())?;
    insert_order(&c, &o).map_err(|e| e.to_string())?;
    if !o.session_id.trim().is_empty() {
        let _ = upsert_customer_from_order(&c, &o);
    }
    auto_backup();
    Ok(o)
}

fn csv_cell(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') || s.contains('\r') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

#[tauri::command]
pub fn export_orders_csv(
    account: Option<String>,
    status: Option<String>,
    query: Option<String>,
    days: Option<u32>,
) -> Result<String, String> {
    let c = conn().map_err(|e| e.to_string())?;
    let mut sql = format!("SELECT {ORDER_COLS} FROM orders WHERE status != 'rejected'");
    let mut vals: Vec<String> = Vec::new();
    if let Some(a) = account.filter(|s| !s.trim().is_empty()) {
        sql.push_str(" AND account = ?");
        vals.push(a);
    }
    if let Some(st) = status.filter(|s| !s.trim().is_empty() && s != "all") {
        sql.push_str(" AND status = ?");
        vals.push(st);
    }
    if let Some(q) = query.filter(|s| !s.trim().is_empty()) {
        sql.push_str(" AND (session_name LIKE ? OR customer_name LIKE ? OR phone LIKE ? OR address LIKE ? OR items LIKE ? OR note LIKE ? OR id LIKE ? OR order_no LIKE ?)");
        let like = format!("%{q}%");
        for _ in 0..8 {
            vals.push(like.clone());
        }
    }
    if let Some(d) = days.filter(|d| *d > 0) {
        sql.push_str(" AND created_at >= ?");
        vals.push((now_ts() - d as i64 * 86400).to_string());
    }
    sql.push_str(" ORDER BY created_at DESC");
    let mut stmt = c.prepare(&sql).map_err(|e| e.to_string())?;
    let orders: Vec<Order> = stmt
        .query_map(rusqlite::params_from_iter(vals.iter()), row_to_order)
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    std::fs::create_dir_all(exports_dir()).map_err(|e| e.to_string())?;
    let path = exports_dir().join(format!(
        "orders_{}.csv",
        chrono::Local::now().format("%Y%m%d_%H%M%S")
    ));
    let mut s = String::from("\u{FEFF}");
    s.push_str("订单号,创建时间,客户,电话,地址,商品明细,金额,交期,备注,状态,确认时间\n");
    for o in &orders {
        let items: Vec<String> = o
            .items
            .iter()
            .map(|it| {
                let mut p = it.name.clone();
                if !it.spec.is_empty() {
                    p.push_str(&format!("({})", it.spec));
                }
                p.push_str(&format!(" x{}", it.qty));
                if let Some(pr) = it.price {
                    p.push_str(&format!(" @{pr}"));
                }
                p
            })
            .collect();
        let row = vec![
            o.id.clone(),
            fmt_ts(o.created_at),
            o.customer_name.clone(),
            o.phone.clone(),
            o.address.clone(),
            items.join("; "),
            o.total_amount.map(|v| format!("{v}")).unwrap_or_default(),
            o.delivery.clone(),
            o.note.clone(),
            status_label(&o.status).to_string(),
            o.confirmed_at.map(fmt_ts).unwrap_or_default(),
        ];
        s.push_str(
            &row.iter()
                .map(|v| csv_cell(v))
                .collect::<Vec<_>>()
                .join(","),
        );
        s.push('\n');
    }
    std::fs::write(&path, s.as_bytes()).map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().to_string())
}

#[tauri::command]
pub fn backup_orders_now() -> Result<String, String> {
    let src = db_path();
    if !src.exists() {
        return Err("订单库尚未创建".into());
    }
    std::fs::create_dir_all(backups_dir()).map_err(|e| e.to_string())?;
    let dst = backups_dir().join(format!(
        "orders_{}.db",
        chrono::Local::now().format("%Y%m%d_%H%M%S")
    ));
    std::fs::copy(&src, &dst).map_err(|e| e.to_string())?;
    Ok(dst.to_string_lossy().to_string())
}

fn auto_backup() {
    if let Err(e) = backup_orders_now() {
        log::warn!("订单自动备份失败：{e}");
    }
}

fn fire_webhook(o: &Order) {
    let url = config::load().order_webhook.trim().to_string();
    if url.is_empty() {
        return;
    }
    let body = serde_json::to_string(o).unwrap_or_default();
    std::thread::spawn(move || {
        let client = match reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                log::warn!("订单 webhook 客户端创建失败：{e}");
                return;
            }
        };
        match client
            .post(&url)
            .header("content-type", "application/json")
            .body(body)
            .send()
        {
            Ok(r) => log::info!("订单 webhook 推送 HTTP {}", r.status()),
            Err(e) => log::warn!("订单 webhook 推送失败：{e}"),
        }
    });
}

// ---------------- AI 订单识别 ----------------

/// 默认 system 提示词（简短角色句）。JSON 模板与规则追加在 user 消息末尾——
/// 实测该模型对 system 里的长格式指令遵循很差，模板放 user 末尾才能稳定按 schema 输出。
pub fn default_order_prompt() -> String {
    "你是微信聊天的订单信息清洗助手。".to_string()
}

/// 追加在 user 末尾的 JSON 模板（字段名固定，解析依赖它）
const ORDER_JSON_TEMPLATE: &str = r#"{"is_order":true 或 false,"confidence":0.0,"reason":"为什么是/不是订单（一句话）","order":{"customer_name":"客户称呼或微信名","items":[{"name":"商品名称","spec":"规格","qty":0,"price":null,"source":"来源：聊天[时间] 或 附件《文件名》"}],"total_amount":null,"address":"","phone":"","delivery":"","note":"","summary":"一句话概括这段聊天的关键信息","evidence":[{"field":"客户/电话/地址/交期/总金额/备注/商品名","source":"来源：聊天[时间] 或 附件《文件名》"}]}}"#;

fn parse_ai_json(raw: &str) -> Option<serde_json::Value> {
    let t = raw.trim();
    let start = t.find('{')?;
    // 从第一个 { 起做括号配平（跳过字符串里的括号与转义），取第一个完整 JSON 对象。
    // 不能用 rfind('}')：模型常在 JSON 后面附解读文字，末尾的 } 会切坏片段。
    let bytes = t.as_bytes();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escaped = false;
    let mut end_idx: Option<usize> = None;
    for i in start..bytes.len() {
        let c = bytes[i];
        if in_str {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                in_str = false;
            }
            continue;
        }
        match c {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    end_idx = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let end = end_idx?;
    if end <= start {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(&t[start..=end]).ok()
}

fn as_f64_loose(v: &serde_json::Value) -> Option<f64> {
    if let Some(n) = v.as_f64() {
        return Some(n);
    }
    let s = v.as_str()?.trim();
    let cleaned: String = s
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '.' || *c == '-')
        .collect();
    cleaned.parse::<f64>().ok()
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

fn pick<'a>(v: &'a serde_json::Value, keys: &[&str]) -> Option<&'a serde_json::Value> {
    for k in keys {
        if let Some(x) = v.get(*k) {
            if !x.is_null() {
                return Some(x);
            }
        }
    }
    None
}

fn pick_str(v: &serde_json::Value, keys: &[&str]) -> String {
    pick(v, keys)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

fn pick_num(v: &serde_json::Value, keys: &[&str]) -> Option<f64> {
    pick(v, keys).and_then(as_f64_loose)
}

/// 解析 AI 清洗结果；字段名做同义词兜底（模型有时用中文键名或别名）。
/// 兼容两种输出：嵌套 {"order":{...}} 或扁平 {...}。
/// 关键词命中即抓取清洗，是不是订单由人工确认，这里不做 is_order 判断。
fn pick_bool(v: &serde_json::Value, keys: &[&str]) -> Option<bool> {
    for k in keys {
        if let Some(x) = v.get(*k) {
            if let Some(b) = x.as_bool() {
                return Some(b);
            }
            if let Some(s) = x.as_str() {
                let t = s.trim().to_lowercase();
                if matches!(t.as_str(), "true" | "yes" | "1" | "是" | "订单" | "是订单") {
                    return Some(true);
                }
                if matches!(t.as_str(), "false" | "no" | "0" | "否" | "不是" | "非订单" | "不是订单") {
                    return Some(false);
                }
            }
        }
    }
    None
}

fn order_from_ai(
    v: &serde_json::Value,
    account: &str,
    session_id: &str,
    session_name: &str,
    msgs: &[db::Msg],
) -> (bool, Option<f64>, String, Order) {
    let o = v.get("order").cloned().unwrap_or_else(|| v.clone());
    // 是否订单：顶层或 order 内；旧模板无该字段时按订单处理（兼容）
    let is_order = pick_bool(v, &["is_order", "是否订单"])
        .or_else(|| pick_bool(&o, &["is_order", "是否订单"]))
        .unwrap_or(true);
    let confidence = v.get("confidence").and_then(as_f64_loose);
    let judge_reason = pick_str(v, &["reason", "理由", "判断依据"]);
    let summary = {
        let s = pick_str(&o, &["summary", "摘要", "总结", "概括"]);
        if s.is_empty() {
            pick_str(v, &["summary", "摘要", "总结", "概括"])
        } else {
            s
        }
    };
    let items: Vec<OrderItem> = pick(&o, &["items", "goods", "products", "商品", "商品明细", "商品列表"])
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|it| {
                    let name = pick_str(it, &["name", "商品", "名称", "商品名称"]);
                    if name.is_empty() {
                        return None;
                    }
                    Some(OrderItem {
                        name,
                        spec: pick_str(it, &["spec", "规格"]),
                        qty: pick_num(it, &["qty", "quantity", "数量"]).unwrap_or(0.0),
                        price: pick_num(it, &["price", "单价", "价格"]),
                        source: pick_str(it, &["source", "来源", "from", "by"]),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let total = pick_num(&o, &["total_amount", "total", "总金额", "金额", "合计"]);
    let ev_val = v
        .get("evidence")
        .cloned()
        .or_else(|| o.get("evidence").cloned());
    let evidence = match ev_val {
        Some(x) if !x.is_null() => serde_json::to_string(&x).unwrap_or_default(),
        _ => String::new(),
    };
    let ai_reason = if is_order {
        if summary.is_empty() { judge_reason.clone() } else { summary.clone() }
    } else if judge_reason.is_empty() {
        summary.clone()
    } else {
        judge_reason.clone()
    };
    let now = now_ts();
    let ids: Vec<i64> = msgs.iter().map(|m| m.local_id).collect();
    let source_time = msgs.iter().map(|m| m.ts).max().unwrap_or(0);
    let order = Order {
        id: gen_id("ORD"),
        account: account.to_string(),
        session_id: session_id.to_string(),
        session_name: session_name.to_string(),
        order_no: String::new(),
        customer_name: pick_str(&o, &["customer_name", "customer", "客户", "客户名称", "客户名", "姓名"]),
        phone: pick_str(&o, &["phone", "tel", "电话", "手机", "联系电话"]),
        address: pick_str(&o, &["address", "addr", "地址", "收货地址"]),
        items,
        total_amount: total,
        delivery: pick_str(&o, &["delivery", "交期", "交货期", "发货时间"]),
        note: pick_str(&o, &["note", "remark", "备注"]),
        source_msg_ids: ids,
        source_time,
        status: "pending_confirm".into(),
        confidence,
        ai_reason: ai_reason.clone(),
        trigger_keyword: String::new(),
        source: "ai".into(),
        evidence,
        version: 1,
        created_at: now,
        updated_at: now,
        confirmed_at: None,
    };
    (is_order, confidence, ai_reason, order)
}

fn get_cursor(c: &Connection, account: &str, session_id: &str) -> i64 {
    c.query_row(
        "SELECT last_ts FROM analysis_cursor WHERE account = ?1 AND session_id = ?2",
        params![account, session_id],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

fn set_cursor(c: &Connection, account: &str, session_id: &str, ts: i64) -> Result<()> {
    c.execute(
        "INSERT INTO analysis_cursor(account, session_id, last_ts) VALUES (?1, ?2, ?3)
         ON CONFLICT(account, session_id) DO UPDATE SET last_ts = MAX(last_ts, excluded.last_ts)",
        params![account, session_id, ts],
    )?;
    Ok(())
}

fn insert_order(c: &Connection, o: &Order) -> Result<()> {
    c.execute(
        "INSERT INTO orders(id, account, session_id, session_name, order_no, customer_name, phone, address, items, total_amount, delivery, note, source_msg_ids, source_time, status, confidence, ai_reason, trigger_keyword, source, evidence, version, created_at, updated_at, confirmed_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24)",
        params![
            o.id,
            o.account,
            o.session_id,
            o.session_name,
            o.order_no,
            o.customer_name,
            o.phone,
            o.address,
            serde_json::to_string(&o.items)?,
            o.total_amount,
            o.delivery,
            o.note,
            serde_json::to_string(&o.source_msg_ids)?,
            o.source_time,
            o.status,
            o.confidence,
            o.ai_reason,
            o.trigger_keyword,
            o.source,
            o.evidence,
            o.version,
            o.created_at,
            o.updated_at,
            o.confirmed_at
        ],
    )?;
    Ok(())
}

fn save_draft(c: &Connection, o: &Order) -> Result<Order> {
    // 仅 AI 草稿按「会话 + 来源时间」去重；手动新建（source_time=0）不去重。
    // 不区分状态：同样的内容（同一批消息）已经处理完成/取消过，也不再重复抓取。
    if o.source_time > 0 {
        let exists: Option<String> = c
            .query_row(
                "SELECT id FROM orders WHERE account = ?1 AND session_id = ?2 AND source_time = ?3 LIMIT 1",
                params![o.account, o.session_id, o.source_time],
                |r| r.get(0),
            )
            .ok();
        if let Some(id) = exists {
            return get_order(c, &id);
        }
    }
    insert_order(c, o)?;
    Ok(o.clone())
}

/// 解析关键词列表：逗号（中英文）/ 分号 / 换行分隔
pub fn parse_keywords(s: &str) -> Vec<String> {
    s.split(|c| matches!(c, ',' | '，' | ';' | '；' | '\n' | '\r'))
        .map(|x| x.trim().to_string())
        .filter(|x| !x.is_empty())
        .collect()
}

/// 当前生效的触发关键词（配置为空则用内置默认）
pub fn effective_keywords() -> Vec<String> {
    let cfg = config::load();
    let raw = if cfg.order_keywords.trim().is_empty() {
        config::default_order_keywords()
    } else {
        cfg.order_keywords.clone()
    };
    parse_keywords(&raw)
}

/// 消息文本是否命中关键词；`*` 表示匹配一切。返回命中的那个关键词
pub fn keyword_hit(text: &str, kws: &[String]) -> Option<String> {
    let lower = text.to_lowercase();
    for k in kws {
        if k == "*" {
            return Some("*".into());
        }
        let kl = k.to_lowercase();
        if !kl.is_empty() && lower.contains(&kl) {
            return Some(k.clone());
        }
    }
    None
}

/// 提炼进度事件：前端据此显示阶段文案、进度条与动画
fn emit_refine(app: &Option<tauri::AppHandle>, phase: &str, done: f64, text: &str) {
    if let Some(a) = app {
        let _ = a.emit(
            "order-refine-progress",
            serde_json::json!({"phase": phase, "done": done, "text": text}),
        );
    }
}

fn resolve_provider(provider_id: &str) -> Result<config::Provider> {
    let cfg = config::load();
    if !provider_id.trim().is_empty() {
        if let Some(p) = cfg.providers.iter().find(|p| p.id == provider_id) {
            return Ok(p.clone());
        }
    }
    if let Some(p) = cfg.providers.iter().find(|p| p.id == cfg.active_provider) {
        return Ok(p.clone());
    }
    cfg.providers
        .first()
        .cloned()
        .ok_or_else(|| anyhow!("未配置 AI 供应商，请先在设置里添加"))
}

fn voice_cache_stem(dec: &Path, session_id: &str, local_id: i64, silk: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let identity = dec.canonicalize().unwrap_or_else(|_| dec.to_path_buf());
    hash.update(identity.to_string_lossy().as_bytes());
    hash.update([0]);
    hash.update(session_id.as_bytes());
    hash.update(local_id.to_le_bytes());
    hash.update(silk);
    hex::encode(hash.finalize())
}

fn resolve_transcription_provider() -> Option<config::Provider> {
    let cfg = config::load();
    cfg.providers
        .iter()
        .find(|p| !cfg.transcription_provider.is_empty() && p.id == cfg.transcription_provider)
        .or_else(|| cfg.providers.iter().find(|p| p.id == cfg.active_provider))
        .or_else(|| cfg.providers.first())
        .cloned()
}

/// 收集会话消息里的语音（SILK → WAV → /audio/transcriptions），返回带时间的转写文本。
/// 最多 6 条；单条失败跳过并记日志，不影响整单。命中过转写缓存的不再重复请求。
async fn collect_voice_texts(
    dec: &Path,
    session_id: &str,
    msgs: &[db::Msg],
) -> Vec<(String, String)> {
    let mut voices: Vec<&db::Msg> = msgs.iter().filter(|m| m.kind == "语音").collect();
    if voices.len() > 6 {
        voices = voices[voices.len() - 6..].to_vec();
    }
    if voices.is_empty() {
        return Vec::new();
    }
    let Some(provider) = resolve_transcription_provider() else {
        log::warn!("订单语音：未配置可用的转写供应商，{} 条语音跳过", voices.len());
        return Vec::new();
    };
    let cfg = config::load();
    let model = if cfg.transcription_model.trim().is_empty() {
        "whisper-1".to_string()
    } else {
        cfg.transcription_model.clone()
    };
    let cache_dir = config::config_dir().join("voice");
    let mut out: Vec<(String, String)> = Vec::new();
    for m in voices {
        let local_id = m.local_id;
        let Some(silk) = crate::media::find_voice_data(dec, session_id, local_id) else {
            log::debug!("订单语音：消息 {local_id} 本地无语音数据，跳过");
            continue;
        };
        let stem = voice_cache_stem(dec, session_id, local_id, &silk);
        let text_path = cache_dir.join(format!("{stem}.txt"));
        if let Ok(cached) = std::fs::read_to_string(&text_path) {
            if !cached.trim().is_empty() {
                out.push((m.time.clone(), cached.trim().to_string()));
                continue;
            }
        }
        let Some(wav_path) = crate::media::export_voice(&silk, &cache_dir, &stem)
            .filter(|p| p.extension().is_some_and(|ext| ext == "wav"))
        else {
            log::warn!("订单语音：消息 {local_id} SILK 解码失败（缺 Python pilk / ffmpeg）");
            continue;
        };
        let Ok(wav) = std::fs::read(&wav_path) else {
            continue;
        };
        if wav.len() > 25 * 1024 * 1024 {
            log::warn!("订单语音：消息 {local_id} 超过 25MB，跳过");
            continue;
        }
        match crate::ai::transcribe_voice(&provider, wav, &model).await {
            Ok(text) if !text.trim().is_empty() => {
                let _ = std::fs::write(&text_path, text.trim());
                out.push((m.time.clone(), text.trim().to_string()));
            }
            Ok(_) => log::warn!("订单语音：消息 {local_id} 转写为空"),
            Err(e) => log::warn!("订单语音：消息 {local_id} 转写失败：{e}"),
        }
    }
    out
}

fn voice_block(voices: &[(String, String)]) -> String {
    if voices.is_empty() {
        return String::new();
    }
    let mut s = format!("\n\n【语音转写】客户发了 {} 条语音，内容如下（按时间）：", voices.len());
    for (time, text) in voices {
        s.push_str(&format!("\n- 语音[{time}]：{text}"));
    }
    s.push_str("\n请把语音里提到的商品、规格、数量、价格一并写入订单明细，source 标为对应「聊天语音[时间]」。");
    s
}

/// 收集会话消息里的图片（图片原图/缩略图 + 视频封面），供多模态一并解析；最多 8 张，取最新
fn collect_message_images(
    db_storage: &str,
    dec: &Path,
    session_id: &str,
    msgs: &[db::Msg],
) -> Vec<(Vec<u8>, String, String)> {
    let dbp = Path::new(db_storage);
    let mut out: Vec<(Vec<u8>, String, String)> = Vec::new();
    const MAX_IMG: usize = 8;
    const MAX_BYTES: usize = 4 * 1024 * 1024;
    let mut pics: Vec<&db::Msg> = msgs.iter().filter(|m| m.kind == "图片").collect();
    if pics.len() > MAX_IMG {
        pics = pics[pics.len() - MAX_IMG..].to_vec();
    }
    for m in pics {
        match crate::media::image_bytes_for_msg(dbp, dec, session_id, m.local_id) {
            Some((bytes, mime)) => {
                if bytes.len() <= MAX_BYTES {
                    out.push((bytes, mime, format!("聊天图片[{}]", m.time)));
                }
            }
            None => log::debug!("订单图片：消息 {} 无本地原图或未缓存图片密钥，跳过", m.local_id),
        }
    }
    let remain = MAX_IMG.saturating_sub(out.len());
    let mut vids: Vec<&db::Msg> = msgs.iter().filter(|m| m.kind == "视频").collect();
    if vids.len() > remain {
        vids = vids[vids.len() - remain..].to_vec();
    }
    for m in vids {
        let md5 = crate::refine_ctx::video_md5(&m.body);
        if let Some(jpg) = crate::media::video_cover(dbp, dec, session_id, m.local_id, md5) {
            if jpg.len() <= MAX_BYTES {
                out.push((jpg, "image/jpeg".into(), format!("聊天视频封面[{}]", m.time)));
            }
        }
    }
    out
}

fn image_block(images: &[(Vec<u8>, String, String)]) -> String {
    if images.is_empty() {
        return String::new();
    }
    let mut s = format!(
        "\n\n【图片】随附 {} 张聊天图片（客户发送的规格图/截图/货样图/视频封面），按顺序对应：",
        images.len()
    );
    for (i, (_, _, src)) in images.iter().enumerate() {
        s.push_str(&format!("\n- 第 {} 张 = {}", i + 1, src));
    }
    s.push_str("\n请把每张图中能看清的文字、规格尺寸、数量、单价读入订单明细，并把该行的 source 标为上面列出的对应来源；看不清或图里没有的内容不要编造。");
    s
}

async fn order_ai_once(
    provider: &config::Provider,
    sys: &str,
    user: &str,
    images: &[(Vec<u8>, String, String)],
) -> Result<String> {
    // 订单清洗输出长且模型有 reasoning 阶段，4096 容易被思考吃光导致 content 为空，单独调高上限
    let mut p = provider.clone();
    if p.max_tokens < 8192 {
        p.max_tokens = 8192;
    }
    // 订单清洗可单独指定更快的模型（设置 → 订单助手 → 清洗模型）；留空跟随供应商
    let order_model = config::load().order_model.trim().to_string();
    if !order_model.is_empty() {
        p.model = order_model;
    }
    let r = if images.is_empty() {
        ai::chat(&p, sys, user).await
    } else {
        let raw_imgs: Vec<(Vec<u8>, String)> = images
            .iter()
            .map(|(b, m, _)| (b.clone(), m.clone()))
            .collect();
        ai::chat_rich(&p, sys, user, &raw_imgs, 300).await
    };
    match &r {
        Ok(s) => log::info!(
            "订单 AI 返回：{} 字（模型 {}），图片 {} 张，预览：{}",
            s.chars().count(),
            p.model,
            images.len(),
            truncate_chars(s.trim(), 200)
        ),
        Err(e) => log::warn!("订单 AI 调用失败（模型 {}）：{e}", p.model),
    }
    r
}

/// 订单 AI 调用：有图走多模态；解析失败重试一次
/// 去掉 user 里的【图片】提示块（退回纯文本时用，避免 AI 凭空编图片内容）
fn strip_image_block(user: &str) -> String {
    let Some(start) = user.find("\n\n【图片】") else {
        return user.to_string();
    };
    let tail = &user[start..];
    let end = tail[1..]
        .find("\n\n【")
        .map(|i| start + 1 + i)
        .unwrap_or(user.len());
    let mut s = String::with_capacity(user.len());
    s.push_str(&user[..start]);
    s.push_str(&user[end..]);
    s
}

async fn order_ai_chat(
    provider: &config::Provider,
    sys: &str,
    user: &str,
    images: &[(Vec<u8>, String, String)],
) -> Result<String> {
    let mut raw = order_ai_once(provider, sys, user, images).await?;
    if parse_ai_json(&raw).is_none() {
        log::warn!("订单 AI 输出无法解析（可能被截断），重试一次");
        if let Ok(r2) = order_ai_once(provider, sys, user, images).await {
            if parse_ai_json(&r2).is_some() {
                raw = r2;
            }
        }
    }
    // 仍解析不了：带图输出过长/模型跑偏时，退回纯文本（聊天+附件照旧，图片提示块一并去掉），避免整单失败
    if parse_ai_json(&raw).is_none() && !images.is_empty() {
        log::warn!("订单 AI 带图两次均无法解析，退回纯文本重试（本条结果的图片明细可能缺失）");
        let plain_user = strip_image_block(user);
        if let Ok(r3) = order_ai_once(provider, sys, &plain_user, &[]).await {
            if parse_ai_json(&r3).is_some() {
                raw = r3;
            }
        }
    }
    Ok(raw)
}

/// 采集消息里附件的正文（pdf / xls / xlsx / docx / 文本等），拼成给 AI 的附件块
fn collect_attachment_texts(db_storage: &str, dec: &Path, msgs: &[db::Msg]) -> String {
    let dbp = Path::new(db_storage);
    let mut parts: Vec<String> = Vec::new();
    let mut with_file: Vec<&db::Msg> = msgs.iter().filter(|m| m.file_name.is_some()).collect();
    // 取最新的 10 个附件（会话很长时最新的采购单才是本次订单）
    if with_file.len() > 10 {
        with_file = with_file[with_file.len() - 10..].to_vec();
    }
    for m in with_file {
        let fname = m.file_name.clone().unwrap_or_default();
        match crate::media::find_attachment(dbp, &fname, m.media_length, Some(m.ts)) {
            Some(p) => match crate::media::preview_any_file(&p) {
                Some(t) => {
                    let t = t.trim();
                    if !t.is_empty() {
                        parts.push(format!(
                            "### 附件：{}\n{}",
                            fname,
                            truncate_chars(t, 3000)
                        ));
                    } else {
                        parts.push(format!("### 附件：{}（内容为空或无法解析）", fname));
                    }
                }
                None => parts.push(format!("### 附件：{}（无法解析正文）", fname)),
            },
            None => parts.push(format!("### 附件：{}（本地未找到文件，仅文件名）", fname)),
        }
    }
    let joined = parts.join("\n\n");
    truncate_chars(&joined, 12000)
}

async fn analyze_inner(
    db_storage: &str,
    dec_dir: &str,
    session_id: &str,
    session_name: &str,
    provider_id: &str,
    since_ts: i64,
    trigger: Option<&str>,
) -> Result<AnalyzeResult> {
    let dec = PathBuf::from(dec_dir);
    let all = db::dump_group(&dec, session_id)?;
    let mut msgs: Vec<db::Msg> = all.into_iter().filter(|m| m.ts > since_ts).collect();
    if msgs.is_empty() {
        return Err(anyhow!("没有新的消息需要分析"));
    }
    if msgs.len() > 80 {
        msgs = msgs[msgs.len() - 80..].to_vec();
    }
    let timeline = db::render_timeline(&msgs);
    let provider = resolve_provider(provider_id)?;
    let cfg = config::load();
    let custom_prompt = !cfg.order_prompt.trim().is_empty();
    let sys = if custom_prompt {
        cfg.order_prompt.clone()
    } else {
        default_order_prompt()
    };
    let timeline_txt = truncate_chars(&timeline, 30000);
    // 客户直接发的附件（xls/xlsx/pdf/docx/文本…）解析正文 + 图片/视频封面多模态，一并送清洗
    let attach_text = collect_attachment_texts(db_storage, &dec, &msgs);
    let images = collect_message_images(db_storage, &dec, session_id, &msgs);
    let img_block = image_block(&images);
    let voice_texts = collect_voice_texts(&dec, session_id, &msgs).await;
    let voice_blk = voice_block(&voice_texts);
    let attach_block = if attach_text.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\n\n【附件正文】（客户直接提供的附件，已解析）\n{}",
            attach_text
        )
    };
    let user = if custom_prompt {
        format!(
            "客户会话：{}\n【消息时间线】\n{}{}{}{}",
            session_name, timeline_txt, attach_block, img_block, voice_blk
        )
    } else {
        // 默认策略：JSON 模板与格式规则放在 user 末尾（该模型对末尾指令遵循最好）
        format!(
            "客户会话：{}\n【消息时间线】\n{}{}{}{}\n\n【任务】把上面聊天里与订单有关的信息清洗后填入下面的 JSON 模板（聊天文本与附件正文都要看，附件通常是采购单/订单明细）。只输出 JSON 对象本身，不要解释、不要 markdown、不要其他文字：\n{}\n规则：只基于原文，不要编造；抽不到的字段用空字符串 / 0 / null；金额单位元，数量用数字，不确定的价格填 null；即使看起来不像订单也照常输出完整 JSON（is_order=false，order 字段留空）。\n订单判定（先判再清洗）：\n- is_order=true：出现明确的新采购/下单/要货/订货需求（买什么、数量、价格或交期等，含随附采购单附件）。\n- is_order=false：招聘求职、广告促销、群聊闲聊、询价未定、售后退换货、催款、订单取消/变更/物流通知——只是提到“订单/采购/下单”字样但不是在下一笔新单。\n- 拿不准时 is_order=false，reason 写清原因。\n来源与精准要求：\n1. 每条商品明细的 source 必须写清来自哪条聊天（带时间）还是哪个附件（带文件名）；客户/电话/地址/交期/总金额/备注每个字段都在 evidence 里给出处。\n2. 不同来源不要混成一张单：聊天里口头说的与附件采购单分开标注来源，不要合在一起；附件只如实标注其单号与出处。\n3. 数字必须与原文一致：单价×数量=小计、合计=各小计之和；对不上或原文没有的填 null，并在备注说明。\n4. 严格按原文：每条明细必须能在聊天文本或附件正文里逐字对上（商品名/规格/数量/单价），不得推测、补全或合并原文没写的规格/数量/价格；原文没有的字段留 null/空字符串，并在备注写明“原文未写…”。\n5. 精简输出：reason / summary / note 每项不超过 120 字，只写关键点，不复述原文；JSON 必须完整闭合，不能被截断。",
            session_name, timeline_txt, attach_block, img_block, voice_blk, ORDER_JSON_TEMPLATE
        )
    };
    let raw = order_ai_chat(&provider, &sys, &user, &images).await?;
    let c = conn()?;
    let account = account_key(db_storage);
    let max_ts = msgs.iter().map(|m| m.ts).max().unwrap_or(0);
    let parsed = parse_ai_json(&raw);
    let (confidence, reason, saved) = match parsed {
        Some(v) => {
            let (is_order, confidence, reason, mut o) =
                order_from_ai(&v, &account, session_id, session_name, &msgs);
            o.trigger_keyword = trigger.unwrap_or("").to_string();
            o.status = if is_order { "pending_confirm".into() } else { "rejected".into() };
            let o = save_draft(&c, &o)?;
            if is_order {
                upsert_customer_from_order(&c, &o)?;
            }
            (confidence, reason, Some(o))
        }
        None => {
            // 兜底：AI 没按 JSON 返回——把原文存进备注，保存一条草稿交给人工确认（保证有反应）
            let now = now_ts();
            let o = Order {
                id: gen_id("ORD"),
                account: account.clone(),
                session_id: session_id.to_string(),
                session_name: session_name.to_string(),
                order_no: String::new(),
                customer_name: session_name.to_string(),
                phone: String::new(),
                address: String::new(),
                items: Vec::new(),
                total_amount: None,
                delivery: String::new(),
                note: truncate_chars(raw.trim(), 1000),
                source_msg_ids: msgs.iter().map(|m| m.local_id).collect(),
                source_time: msgs.iter().map(|m| m.ts).max().unwrap_or(0),
                status: "rejected".into(),
                confidence: None,
                ai_reason: "AI 未按 JSON 返回，原文已存入备注".into(),
                trigger_keyword: trigger.unwrap_or("").to_string(),
                source: "ai".into(),
                evidence: String::new(),
                version: 1,
                created_at: now,
                updated_at: now,
                confirmed_at: None,
            };
            let saved = save_draft(&c, &o)?;
            (None, "AI 未按 JSON 返回，原文已存入备注".to_string(), Some(saved))
        }
    };
    set_cursor(&c, &account, session_id, max_ts)?;
    let is_order = saved.as_ref().map(|o| o.status != "rejected").unwrap_or(false);
    Ok(AnalyzeResult {
        is_order,
        confidence: confidence.unwrap_or(0.0),
        reason,
        order: if is_order { saved } else { None },
        analyzed: msgs.len(),
        raw,
        keyword: trigger.map(|s| s.to_string()),
    })
}

#[tauri::command]
pub async fn analyze_session_order(
    db_storage: String,
    dec_dir: String,
    session_id: String,
    session_name: String,
    provider_id: Option<String>,
    since_ts: Option<i64>,
) -> Result<AnalyzeResult, String> {
    analyze_inner(
        &db_storage,
        &dec_dir,
        &session_id,
        &session_name,
        provider_id.as_deref().unwrap_or(""),
        since_ts.unwrap_or(0),
        None,
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn orders_auto_scan(
    app: tauri::AppHandle,
    db_storage: String,
    dec_dir: String,
    max_ts: i64,
    prev_max_ts: i64,
) -> Result<Vec<Order>, String> {
    if ORDER_BUSY.swap(true, Ordering::SeqCst) {
        return Ok(Vec::new());
    }
    let res = auto_scan_inner(&app, &db_storage, &dec_dir, max_ts, prev_max_ts).await;
    ORDER_BUSY.store(false, Ordering::SeqCst);
    match res {
        Ok(v) => Ok(v),
        Err(e) => {
            log::warn!("订单自动识别失败：{e}");
            Ok(Vec::new())
        }
    }
}

async fn auto_scan_inner(
    app: &tauri::AppHandle,
    db_storage: &str,
    dec_dir: &str,
    max_ts: i64,
    prev_max_ts: i64,
) -> Result<Vec<Order>> {
    let cfg = config::load();
    if !cfg.order_auto {
        return Ok(Vec::new());
    }
    if cfg.providers.is_empty() {
        return Ok(Vec::new());
    }
    let keywords = effective_keywords();
    let dec = PathBuf::from(dec_dir);
    let account = account_key(db_storage);
    let sessions = db::list_sessions(&dec)?;
    let mut candidates: Vec<db::Session> = {
        let c = conn()?;
        let mut v: Vec<db::Session> = sessions
            .into_iter()
            .filter(|s| s.last_time > prev_max_ts && s.last_time <= max_ts)
            .filter(|s| get_cursor(&c, &account, &s.id) < s.last_time)
            .collect();
        v.truncate(4);
        v
    };
    let mut out = Vec::new();
    for s in candidates.drain(..) {
        let c = conn()?;
        let since = get_cursor(&c, &account, &s.id);
        // 先读新增消息做本地关键词过滤，命中才送 AI（省 token，也避免闲聊被误判成订单）
        let new_msgs: Vec<db::Msg> = match db::dump_group(&dec, &s.id) {
            Ok(all) => all.into_iter().filter(|m| m.ts > since).collect(),
            Err(e) => {
                log::warn!("订单助手：读取会话 {} 失败：{e}", s.name);
                continue;
            }
        };
        if new_msgs.is_empty() {
            continue;
        }
        let hay = new_msgs
            .iter()
            .map(|m| format!("{} {}", m.sender, m.body))
            .collect::<Vec<_>>()
            .join("\n");
        let Some(kw) = keyword_hit(&hay, &keywords) else {
            // 未命中关键词：只推进游标，不调 AI
            let last_ts = new_msgs.iter().map(|m| m.ts).max().unwrap_or(0);
            let _ = set_cursor(&c, &account, &s.id, last_ts);
            log::debug!("订单助手：{} 新消息未命中关键词，跳过 AI", s.name);
            continue;
        };
        log::info!("订单助手：{} 命中关键词「{}」，送 AI 分析", s.name, kw);
        match analyze_inner(db_storage, dec_dir, &s.id, &s.name, "", since, Some(&kw)).await {
            Ok(r) => {
                if let Some(o) = r.order {
                    let _ = app.emit("order-draft", &o);
                    out.push(o);
                }
            }
            Err(e) => log::warn!("订单自动识别跳过 {}：{e}", s.name),
        }
    }
    if !out.is_empty() {
        let _ = app.emit("orders-changed", serde_json::json!({"new": out.len()}));
    }
    Ok(out)
}

// ---------------- 订单抓取服务（启动 / 运行 / 关闭 状态机） ----------------

#[derive(Debug, Clone, Serialize)]
pub struct OrderServiceStatus {
    pub state: String, // stopped | starting | running | stopping
    pub started_at: Option<i64>,
    pub last_scan: Option<i64>,
    pub drafts_total: u64,
    pub scans: u64,
    pub last_error: String,
    pub last_result: String,
}

struct SvcState {
    state: String,
    started_at: Option<i64>,
    last_scan: Option<i64>,
    drafts_total: u64,
    scans: u64,
    last_error: String,
    last_result: String,
    stop: bool,
}

static ORDER_SVC: std::sync::OnceLock<std::sync::Mutex<SvcState>> = std::sync::OnceLock::new();

fn svc() -> &'static std::sync::Mutex<SvcState> {
    ORDER_SVC.get_or_init(|| {
        std::sync::Mutex::new(SvcState {
            state: "stopped".into(),
            started_at: None,
            last_scan: None,
            drafts_total: 0,
            scans: 0,
            last_error: String::new(),
            last_result: String::new(),
            stop: false,
        })
    })
}

fn svc_snapshot() -> OrderServiceStatus {
    let g = svc().lock().unwrap_or_else(|e| e.into_inner());
    OrderServiceStatus {
        state: g.state.clone(),
        started_at: g.started_at,
        last_scan: g.last_scan,
        drafts_total: g.drafts_total,
        scans: g.scans,
        last_error: g.last_error.clone(),
        last_result: g.last_result.clone(),
    }
}

fn emit_svc(app: &tauri::AppHandle) {
    let _ = app.emit("orders-service", svc_snapshot());
}

#[tauri::command]
pub fn orders_service_status() -> OrderServiceStatus {
    svc_snapshot()
}

#[tauri::command]
pub fn orders_service_stop(app: tauri::AppHandle) -> OrderServiceStatus {
    {
        let mut g = svc().lock().unwrap_or_else(|e| e.into_inner());
        if g.state == "running" || g.state == "starting" {
            g.state = "stopping".into();
            g.stop = true;
        }
    }
    let mut cfg = config::load();
    if cfg.order_auto {
        cfg.order_auto = false;
        let _ = config::save(&cfg);
    }
    emit_svc(&app);
    svc_snapshot()
}

#[tauri::command]
pub async fn orders_service_start(
    app: tauri::AppHandle,
    db_storage: String,
    dec_dir: String,
) -> Result<OrderServiceStatus, String> {
    {
        let g = svc().lock().unwrap_or_else(|e| e.into_inner());
        if g.state == "running" || g.state == "starting" {
            return Err("服务已在运行".into());
        }
        if g.state == "stopping" {
            return Err("服务正在关闭，请稍后再启动".into());
        }
    }
    // 前置检查：参数与依赖
    if db_storage.trim().is_empty() || dec_dir.trim().is_empty() {
        return Err("请先加载微信账号（未选择数据目录）".into());
    }
    if !Path::new(&dec_dir).is_dir() {
        return Err("解密目录不存在，请先在「提炼」页加载账号".into());
    }
    if config::load().providers.is_empty() {
        return Err("请先在设置里配置 AI 供应商".into());
    }
    // 进入启动中
    {
        let mut g = svc().lock().unwrap_or_else(|e| e.into_inner());
        g.state = "starting".into();
        g.stop = false;
        g.started_at = None;
        g.last_scan = None;
        g.scans = 0;
        g.drafts_total = 0;
        g.last_error.clear();
        g.last_result.clear();
    }
    let mut cfg = config::load();
    if !cfg.order_auto {
        cfg.order_auto = true;
        let _ = config::save(&cfg);
    }
    emit_svc(&app);

    // 后台线程：真正初始化 → running → 周期扫描
    let app2 = app.clone();
    std::thread::Builder::new()
        .name("orders-service".into())
        .spawn(move || {
            // 启动阶段：真正读一次会话列表，确认解密数据可用
            let init_err = match db::list_sessions(Path::new(&dec_dir)) {
                Ok(s) if !s.is_empty() => None,
                Ok(_) => Some("解密目录里没有会话数据，请先在「提炼」页加载账号".to_string()),
                Err(e) => Some(format!("读取会话失败：{e}")),
            };
            if let Some(e) = init_err {
                let mut g = svc().lock().unwrap_or_else(|x| x.into_inner());
                g.state = "stopped".into();
                g.stop = false;
                g.last_error = e;
                drop(g);
                emit_svc(&app2);
                return;
            }
            {
                let mut g = svc().lock().unwrap_or_else(|e| e.into_inner());
                if g.stop {
                    g.state = "stopped".into();
                    g.stop = false;
                    drop(g);
                    emit_svc(&app2);
                    return;
                }
                g.state = "running".into();
                g.started_at = Some(now_ts());
            }
            emit_svc(&app2);
            loop {
                {
                    let g = svc().lock().unwrap_or_else(|e| e.into_inner());
                    if g.stop {
                        break;
                    }
                }
                let r = tauri::async_runtime::block_on(service_scan_once(&app2, &db_storage, &dec_dir));
                {
                    let mut g = svc().lock().unwrap_or_else(|e| e.into_inner());
                    g.last_scan = Some(now_ts());
                    g.scans += 1;
                    match r {
                        Ok((cand, analyzed, drafts)) => {
                            g.drafts_total += drafts as u64;
                            g.last_error.clear();
                            g.last_result = format!(
                                "本轮扫描 {cand} 个活跃会话，命中关键词 {analyzed} 个，生成草稿 {drafts} 个"
                            );
                        }
                        Err(e) => {
                            g.last_error = e;
                        }
                    }
                }
                emit_svc(&app2);
                // 2 秒间隔（100ms 分片，关闭信号能及时响应；AI 调用中则等它完成）
                for _ in 0..20 {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    let g = svc().lock().unwrap_or_else(|e| e.into_inner());
                    if g.stop {
                        break;
                    }
                }
            }
            let mut g = svc().lock().unwrap_or_else(|e| e.into_inner());
            g.state = "stopped".into();
            g.stop = false;
            g.started_at = None;
            drop(g);
            emit_svc(&app2);
        })
        .map_err(|e| e.to_string())?;

    Ok(svc_snapshot())
}

/// 服务的一轮扫描：找有新消息的会话 → 关键词命中 → AI 清洗 → 草稿入库
/// 返回 (活跃会话数, 命中关键词分析数, 生成草稿数)
async fn service_scan_once(
    app: &tauri::AppHandle,
    db_storage: &str,
    dec_dir: &str,
) -> std::result::Result<(usize, usize, usize), String> {
    let keywords = effective_keywords();
    let dec = PathBuf::from(dec_dir);
    let account = account_key(db_storage);
    let sessions = db::list_sessions(&dec).map_err(|e| e.to_string())?;
    let mut candidates: Vec<db::Session> = {
        let c = conn().map_err(|e| e.to_string())?;
        let mut v: Vec<db::Session> = sessions
            .into_iter()
            .filter(|s| get_cursor(&c, &account, &s.id) < s.last_time)
            .collect();
        v.truncate(4);
        v
    };
    let cand_n = candidates.len();
    let mut analyzed = 0usize;
    let mut drafts = 0usize;
    for s in candidates.drain(..) {
        {
            let g = svc().lock().unwrap_or_else(|e| e.into_inner());
            if g.stop {
                break;
            }
        }
        let c = conn().map_err(|e| e.to_string())?;
        let since = get_cursor(&c, &account, &s.id);
        let new_msgs: Vec<db::Msg> = match db::dump_group(&dec, &s.id) {
            Ok(all) => all.into_iter().filter(|m| m.ts > since).collect(),
            Err(e) => {
                log::warn!("订单服务：读取会话 {} 失败：{e}", s.name);
                continue;
            }
        };
        if new_msgs.is_empty() {
            continue;
        }
        let hay = new_msgs
            .iter()
            .map(|m| format!("{} {}", m.sender, m.body))
            .collect::<Vec<_>>()
            .join("\n");
        let Some(kw) = keyword_hit(&hay, &keywords) else {
            let last_ts = new_msgs.iter().map(|m| m.ts).max().unwrap_or(0);
            let _ = set_cursor(&c, &account, &s.id, last_ts);
            continue;
        };
        log::info!("订单服务：{} 命中关键词「{}」，送 AI 清洗", s.name, kw);
        analyzed += 1;
        match analyze_inner(db_storage, dec_dir, &s.id, &s.name, "", since, Some(&kw)).await {
            Ok(r) => {
                if let Some(o) = r.order {
                    let _ = app.emit("order-draft", &o);
                    drafts += 1;
                }
            }
            Err(e) => log::warn!("订单服务：{} 分析失败：{e}", s.name),
        }
    }
    Ok((cand_n, analyzed, drafts))
}

#[tauri::command]
pub async fn order_reply_suggestion(
    order_id: String,
    provider_id: Option<String>,
) -> Result<String, String> {
    let c = conn().map_err(|e| e.to_string())?;
    let o = get_order(&c, &order_id).map_err(|e| e.to_string())?;
    let provider =
        resolve_provider(provider_id.as_deref().unwrap_or("")).map_err(|e| e.to_string())?;
    let sys = "你是微信客服。根据订单信息，用中文给客户写一条简洁自然的回复，用于确认订单内容并请对方核对收货信息。只输出回复文本，不要解释。";
    let items = o
        .items
        .iter()
        .map(|it| {
            format!(
                "{}{} x{} {}",
                it.name,
                if it.spec.is_empty() {
                    String::new()
                } else {
                    format!("({})", it.spec)
                },
                it.qty,
                it.price.map(|p| format!("@{p}元")).unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let user = format!(
        "客户：{}\n商品：{}\n总金额：{}\n地址：{}\n电话：{}\n交期：{}\n备注：{}\n状态：{}",
        if o.customer_name.is_empty() {
            &o.session_name
        } else {
            &o.customer_name
        },
        items,
        o.total_amount
            .map(|v| format!("{v}元"))
            .unwrap_or_else(|| "待确认".into()),
        if o.address.is_empty() {
            "待确认"
        } else {
            &o.address
        },
        if o.phone.is_empty() {
            "待确认"
        } else {
            &o.phone
        },
        if o.delivery.is_empty() {
            "待确认"
        } else {
            &o.delivery
        },
        if o.note.is_empty() { "无" } else { &o.note },
        status_label(&o.status),
    );
    ai::chat(&provider, sys, &user)
        .await
        .map_err(|e| e.to_string())
}

// ---------------- 提炼前脱敏 ----------------

/// 手机号 / 身份证 / 银行卡 / 邮箱 → 占位符（本地正则，纯字符串处理）
pub fn redact_pii(text: &str) -> String {
    use regex::Regex;
    use std::sync::OnceLock;
    static RE_EMAIL: OnceLock<Regex> = OnceLock::new();
    static RE_ID: OnceLock<Regex> = OnceLock::new();
    static RE_BANK: OnceLock<Regex> = OnceLock::new();
    static RE_PHONE: OnceLock<Regex> = OnceLock::new();
    // 不用 \b：中文字符在 Rust regex 里也是 word char，数字紧贴中文（“电话13800138000”）会漏脱敏
    let email = RE_EMAIL
        .get_or_init(|| Regex::new(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}").unwrap());
    let id = RE_ID.get_or_init(|| Regex::new(r"\d{17}[\dXx]").unwrap());
    let bank = RE_BANK.get_or_init(|| Regex::new(r"\d{16,19}").unwrap());
    let phone = RE_PHONE.get_or_init(|| Regex::new(r"1[3-9]\d{9}").unwrap());
    let s = email.replace_all(text, "[邮箱]");
    let s = id.replace_all(&s, "[身份证]");
    let s = bank.replace_all(&s, "[银行卡]");
    let s = phone.replace_all(&s, "[手机号]");
    s.into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_masks_phone_and_id() {
        let out = redact_pii("电话 13800138000 邮箱 a.b@example.com 身份证 110101199001011234");
        assert!(out.contains("[手机号]"));
        assert!(out.contains("[邮箱]"));
        assert!(out.contains("[身份证]"));
        assert!(!out.contains("13800138000"));
    }

    #[test]
    fn redact_masks_phone_adjacent_to_chinese() {
        let out = redact_pii("我的电话13800138000请打这个");
        assert!(out.contains("[手机号]"));
        assert!(!out.contains("13800138000"));
    }

    #[test]
    fn parse_ai_json_strips_fence() {
        let raw = "```json\n{\"is_order\": true, \"confidence\": 0.9}\n```";
        let v = parse_ai_json(raw).unwrap();
        assert_eq!(v["is_order"], true);
    }

    #[test]
    fn keywords_parse_and_hit() {
        let kws = parse_keywords("下单，订货\n要货, 来一单");
        assert_eq!(kws, vec!["下单", "订货", "要货", "来一单"]);
        assert_eq!(keyword_hit("老板在吗", &kws), None);
        assert_eq!(keyword_hit("我要下单了", &kws).as_deref(), Some("下单"));
        assert_eq!(keyword_hit("hello 来一单 谢谢", &kws).as_deref(), Some("来一单"));
        // 英文关键词大小写不敏感
        let kws2 = parse_keywords("ORDER");
        assert_eq!(keyword_hit("new order please", &kws2).as_deref(), Some("ORDER"));
        // * 匹配一切
        let kws3 = parse_keywords("*");
        assert!(keyword_hit("随便什么内容", &kws3).is_some());
    }
}

#[cfg(test)]
mod parse_ai_json_extra_tests {
    use super::parse_ai_json;

    #[test]
    fn parse_ai_json_handles_trailing_prose() {
        let raw = "```json\n{\"is_order\": true, \"order\": {\"items\": []}}\n```\n说明：图中是一张表格，包含 {括号} 和 \"引号\"。";
        let v = parse_ai_json(raw).unwrap();
        assert_eq!(v["is_order"], true);
    }

    #[test]
    fn parse_ai_json_handles_nested_and_escaped() {
        let raw = "{\"a\":{\"b\":\"x}y\"},\"c\":[{\"d\":1}]}\n后面还有话}";
        let v = parse_ai_json(raw).unwrap();
        assert_eq!(v["a"]["b"], "x}y");
        assert_eq!(v["c"][0]["d"], 1);
    }
}
